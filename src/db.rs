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

/// One search hit: the message plus a snippet of its body with the matched
/// text wrapped in `[...]` and surrounding context trimmed with `…`.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub message: Message,
    pub snippet: String,
}

/// FTS5 `snippet()` window: number of tokens of context to keep.
const SNIPPET_TOKENS: i64 = 16;

fn fts_term(query: &str) -> String {
    format!("\"{}\"", query.replace('"', "\"\""))
}

/// Build a snippet around the first case-insensitive occurrence of `needle`
/// in `body`, mirroring the FTS5 snippet format (`[...]` markers, `…`
/// ellipses). Used for the short-query LIKE path, which cannot call the
/// FTS5 `snippet()` function.
fn make_snippet(body: &str, needle: &str) -> String {
    let flat: String = body.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
    let lower = flat.to_lowercase();
    let needle_lower = needle.to_lowercase();
    let Some(byte_idx) = lower.find(&needle_lower) else {
        return flat;
    };
    // Work in char indices so multi-byte text is never split.
    let char_idx = lower[..byte_idx].chars().count();
    let match_len = needle_lower.chars().count();
    make_snippet_window(&flat, char_idx, match_len)
}

/// Snippet around the char range `start..start + len` of `flat` (already
/// newline-flattened), with `[...]` markers and `…` ellipses, mirroring the
/// FTS5 snippet format.
fn make_snippet_window(flat: &str, start: usize, len: usize) -> String {
    let chars: Vec<char> = flat.chars().collect();
    let context = 24usize;
    let win_start = start.saturating_sub(context);
    let win_end = (start + len + context).min(chars.len());
    let mut out = String::new();
    if win_start > 0 {
        out.push('…');
    }
    out.extend(&chars[win_start..start]);
    out.push('[');
    out.extend(&chars[start..(start + len).min(chars.len())]);
    out.push(']');
    out.extend(&chars[(start + len).min(chars.len())..win_end]);
    if win_end < chars.len() {
        out.push('…');
    }
    out
}

/// How a search query is matched against message bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    /// The whole body equals the query (case-insensitive).
    Exact,
    /// The body contains the query as a substring (the historical default:
    /// FTS5 trigram phrase for queries of 3+ chars, `LIKE` below that).
    Partial,
    /// Typo-tolerant match: some window of the body is within a small
    /// Levenshtein distance of the query. Hits are ordered by distance,
    /// then oldest first.
    Fuzzy,
}

/// Edit-distance budget for fuzzy mode, scaled by query length in chars:
/// 1 for 3-5 chars, 2 for 6-8, 3 for 9+. Queries shorter than 3 chars get
/// no budget and fuzzy mode falls back to partial matching.
fn fuzzy_max_distance(query_chars: usize) -> usize {
    if query_chars < 3 {
        0
    } else {
        (query_chars / 3).clamp(1, 3)
    }
}

/// Levenshtein distance with an early exit: once every cell of a row
/// exceeds `max_dist`, the final distance cannot come back within budget,
/// so `max_dist + 1` is returned as a "too far" sentinel.
fn levenshtein_capped(a: &[char], b: &[char], max_dist: usize) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    if a.len().abs_diff(b.len()) > max_dist {
        return max_dist + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        let mut row_min = cur[0];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
            row_min = row_min.min(cur[j + 1]);
        }
        if row_min > max_dist {
            return max_dist + 1;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Best fuzzy match of `query` inside `body`: `(distance, start_char,
/// window_len_chars)` for the window with the smallest Levenshtein distance
/// to the query (earliest window wins ties), or `None` when even the best
/// window exceeds the distance budget. Matching is case-insensitive and
/// char-based, so multi-byte text is never split.
fn fuzzy_best(body: &str, query: &str) -> Option<(usize, usize, usize)> {
    let q: Vec<char> = query.to_lowercase().chars().collect();
    let max_dist = fuzzy_max_distance(q.len());
    if max_dist == 0 {
        return None;
    }
    let flat: String = body.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
    let flat_lower = flat.to_lowercase();
    let b: Vec<char> = flat_lower.chars().collect();
    if b.is_empty() {
        return None;
    }
    // Pigeonhole prefilter: a window within `max_dist` edits of the query
    // must contain at least one of the `max_dist + 1` query segments
    // verbatim. Bodies failing this cannot match, so skip the DP entirely.
    let parts = max_dist + 1;
    let seg_ok = (0..parts).any(|i| {
        let s = i * q.len() / parts;
        let e = (i + 1) * q.len() / parts;
        e > s && flat_lower.contains(&q[s..e].iter().collect::<String>())
    });
    if !seg_ok {
        return None;
    }
    let min_len = q.len().saturating_sub(max_dist).max(1);
    let max_len = (q.len() + max_dist).min(b.len());
    let mut best: Option<(usize, usize, usize)> = None;
    for start in 0..b.len() {
        for len in min_len..=max_len {
            if start + len > b.len() {
                break;
            }
            let d = levenshtein_capped(&q, &b[start..start + len], max_dist);
            if best.is_none_or(|(bd, _, _)| d < bd) {
                best = Some((d, start, len));
                if d == 0 {
                    return best;
                }
            }
        }
    }
    best.filter(|(d, _, _)| *d <= max_dist)
}

fn search_hits_partial(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let long = query.chars().count() >= 3;
    let mut hits = Vec::new();
    if long {
        let sql = format!(
            "SELECT m.chat_key,c.chat_name,m.ts_ms,m.sender,m.body,m.source,m.source_id, snippet(messages_fts, 0, '[', ']', '…', {SNIPPET_TOKENS}) FROM messages_fts JOIN messages m ON m.id = messages_fts.rowid JOIN chats c USING(chat_key) WHERE messages_fts MATCH :term AND {CHAT_FILTER} ORDER BY m.ts_ms ASC,m.id ASC LIMIT :limit"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::named_params! {
                ":term": fts_term(query),
                ":chat": chat,
                ":limit": i64::try_from(limit).unwrap_or(i64::MAX),
            },
            |r| {
                Ok(SearchHit {
                    message: map_message(r)?,
                    snippet: r.get(7)?,
                })
            },
        )?;
        for h in rows {
            hits.push(h?);
        }
    } else {
        let sql = format!(
            "SELECT m.chat_key,c.chat_name,m.ts_ms,m.sender,m.body,m.source,m.source_id FROM messages m JOIN chats c USING(chat_key) WHERE m.body LIKE '%' || :term || '%' AND {CHAT_FILTER} ORDER BY m.ts_ms ASC,m.id ASC LIMIT :limit"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::named_params! {
                ":term": query,
                ":chat": chat,
                ":limit": i64::try_from(limit).unwrap_or(i64::MAX),
            },
            map_message,
        )?;
        for m in rows {
            let m = m?;
            let snippet = make_snippet(&m.body, query);
            hits.push(SearchHit { message: m, snippet });
        }
    }
    Ok(hits)
}

pub fn search_hits(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    search_hits_mode(conn, query, chat, limit, SearchMode::Partial)
}

/// Search with an explicit [`SearchMode`]. Partial is the historical
/// behavior; Exact requires the whole body to equal the query; Fuzzy scans
/// the (chat-filtered) messages in Rust and ranks typo-tolerant matches by
/// edit distance, then oldest first.
pub fn search_hits_mode(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
    limit: usize,
    mode: SearchMode,
) -> Result<Vec<SearchHit>> {
    match mode {
        SearchMode::Partial => search_hits_partial(conn, query, chat, limit),
        SearchMode::Exact => {
            let sql = format!(
                "SELECT m.chat_key,c.chat_name,m.ts_ms,m.sender,m.body,m.source,m.source_id FROM messages m JOIN chats c USING(chat_key) WHERE LOWER(m.body) = LOWER(:term) AND {CHAT_FILTER} ORDER BY m.ts_ms ASC,m.id ASC LIMIT :limit"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::named_params! {
                    ":term": query,
                    ":chat": chat,
                    ":limit": i64::try_from(limit).unwrap_or(i64::MAX),
                },
                map_message,
            )?;
            let mut hits = Vec::new();
            for m in rows {
                let m = m?;
                let snippet = make_snippet(&m.body, query);
                hits.push(SearchHit { message: m, snippet });
            }
            Ok(hits)
        }
        SearchMode::Fuzzy => {
            if fuzzy_max_distance(query.chars().count()) == 0 {
                return search_hits_partial(conn, query, chat, limit);
            }
            let mut scored: Vec<(usize, SearchHit)> = Vec::new();
            for m in fetch_messages(conn, chat)? {
                if let Some((dist, start, len)) = fuzzy_best(&m.body, query) {
                    let flat: String = m
                        .body
                        .chars()
                        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                        .collect();
                    let snippet = make_snippet_window(&flat, start, len);
                    scored.push((dist, SearchHit { message: m, snippet }));
                }
            }
            // Stable sort: distance first, fetch order (oldest first) breaks ties.
            scored.sort_by_key(|(dist, _)| *dist);
            Ok(scored
                .into_iter()
                .take(limit)
                .map(|(_, hit)| hit)
                .collect())
        }
    }
}

/// All messages matching the chat filter, oldest first (fuzzy scanning and
/// counting share this fetch).
fn fetch_messages(conn: &Connection, chat: Option<&str>) -> Result<Vec<Message>> {
    let sql = format!(
        "SELECT m.chat_key,c.chat_name,m.ts_ms,m.sender,m.body,m.source,m.source_id FROM messages m JOIN chats c USING(chat_key) WHERE {CHAT_FILTER} ORDER BY m.ts_ms ASC,m.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::named_params! { ":chat": chat }, map_message)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Total number of messages matching `query` (and the optional chat filter),
/// ignoring any result limit.
pub fn search_count(conn: &Connection, query: &str, chat: Option<&str>) -> Result<usize> {
    search_count_mode(conn, query, chat, SearchMode::Partial)
}

/// [`search_count`] with an explicit [`SearchMode`].
pub fn search_count_mode(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
    mode: SearchMode,
) -> Result<usize> {
    match mode {
        SearchMode::Partial => search_count_partial(conn, query, chat),
        SearchMode::Exact => {
            let sql = format!(
                "SELECT count(*) FROM messages m JOIN chats c USING(chat_key) WHERE LOWER(m.body) = LOWER(:term) AND {CHAT_FILTER}"
            );
            let count: i64 = conn.query_row(
                &sql,
                rusqlite::named_params! { ":term": query, ":chat": chat },
                |r| r.get(0),
            )?;
            Ok(usize::try_from(count).unwrap_or(0))
        }
        SearchMode::Fuzzy => {
            if fuzzy_max_distance(query.chars().count()) == 0 {
                return search_count_partial(conn, query, chat);
            }
            Ok(fetch_messages(conn, chat)?
                .iter()
                .filter(|m| fuzzy_best(&m.body, query).is_some())
                .count())
        }
    }
}

fn search_count_partial(conn: &Connection, query: &str, chat: Option<&str>) -> Result<usize> {
    let long = query.chars().count() >= 3;
    let (predicate, term) = if long {
        (
            "m.id IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH :term)",
            fts_term(query),
        )
    } else {
        ("m.body LIKE '%' || :term || '%'", query.to_string())
    };
    let sql = format!(
        "SELECT count(*) FROM messages m JOIN chats c USING(chat_key) WHERE {predicate} AND {CHAT_FILTER}"
    );
    let count: i64 = conn.query_row(
        &sql,
        rusqlite::named_params! { ":term": term, ":chat": chat },
        |r| r.get(0),
    )?;
    Ok(usize::try_from(count).unwrap_or(0))
}

/// Hit counts per chat for `query`, as `(chat_key, chat_name, hits)`,
/// ordered by hits descending, then chat name.
pub fn search_counts_by_chat(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
) -> Result<Vec<(String, String, usize)>> {
    search_counts_by_chat_mode(conn, query, chat, SearchMode::Partial)
}

/// [`search_counts_by_chat`] with an explicit [`SearchMode`].
pub fn search_counts_by_chat_mode(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
    mode: SearchMode,
) -> Result<Vec<(String, String, usize)>> {
    match mode {
        SearchMode::Partial => search_counts_by_chat_partial(conn, query, chat),
        SearchMode::Exact => {
            let sql = format!(
                "SELECT m.chat_key,c.chat_name,count(*) FROM messages m JOIN chats c USING(chat_key) WHERE LOWER(m.body) = LOWER(:term) AND {CHAT_FILTER} GROUP BY m.chat_key,c.chat_name ORDER BY count(*) DESC,c.chat_name ASC,m.chat_key ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::named_params! { ":term": query, ":chat": chat },
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        usize::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                    ))
                },
            )?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
        SearchMode::Fuzzy => {
            if fuzzy_max_distance(query.chars().count()) == 0 {
                return search_counts_by_chat_partial(conn, query, chat);
            }
            let mut counts: std::collections::BTreeMap<(String, String), usize> =
                std::collections::BTreeMap::new();
            for m in fetch_messages(conn, chat)? {
                if fuzzy_best(&m.body, query).is_some() {
                    *counts.entry((m.chat_key, m.chat_name)).or_default() += 1;
                }
            }
            let mut out: Vec<(String, String, usize)> = counts
                .into_iter()
                .map(|((key, name), n)| (key, name, n))
                .collect();
            out.sort_by(|a, b| b.2.cmp(&a.2).then(a.1.cmp(&b.1)).then(a.0.cmp(&b.0)));
            Ok(out)
        }
    }
}

fn search_counts_by_chat_partial(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
) -> Result<Vec<(String, String, usize)>> {
    let long = query.chars().count() >= 3;
    let (predicate, term) = if long {
        (
            "m.id IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH :term)",
            fts_term(query),
        )
    } else {
        ("m.body LIKE '%' || :term || '%'", query.to_string())
    };
    let sql = format!(
        "SELECT m.chat_key,c.chat_name,count(*) FROM messages m JOIN chats c USING(chat_key) WHERE {predicate} AND {CHAT_FILTER} GROUP BY m.chat_key,c.chat_name ORDER BY count(*) DESC,c.chat_name ASC,m.chat_key ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::named_params! { ":term": term, ":chat": chat },
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                usize::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
            ))
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn search(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
    limit: usize,
) -> Result<Vec<Message>> {
    Ok(search_hits(conn, query, chat, limit)?
        .into_iter()
        .map(|h| h.message)
        .collect())
}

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
/// = every chat), oldest first.
pub fn export_messages(conn: &Connection, chat: Option<&str>) -> Result<Vec<Message>> {
    let sql = format!(
        "SELECT m.chat_key,c.chat_name,m.ts_ms,m.sender,m.body,m.source,m.source_id FROM messages m JOIN chats c USING(chat_key) WHERE {CHAT_FILTER} ORDER BY m.ts_ms ASC,m.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::named_params! { ":chat": chat }, map_message)?;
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
    fn search_snippets_and_counts() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize(&conn).unwrap();
        let mut mk = |name: &str, lines: &str| {
            let (n, messages) = crate::export::parse_export(&format!(
                "[LINE] {name}とのトーク履歴\n2025/10/31(金)\n{lines}"
            ))
            .unwrap();
            let chat = ChatInfo {
                chat_key: format!("export:{n}"),
                chat_name: n,
                chat_type: String::new(),
            };
            import(&mut conn, &chat, &messages).unwrap();
        };
        mk(
            "Alice",
            "09:12\tBob\t明日は雨らしいから傘を持っていく\n09:13\tAlice\t雨なら駅で待ち合わせよう",
        );
        mk("Carol", "10:00\tDave\t雨の日の運転は気をつけて");

        // Total count ignores the limit and respects the chat filter.
        assert_eq!(search_count(&conn, "雨らし", None).unwrap(), 1);
        assert_eq!(search_count(&conn, "雨", None).unwrap(), 3);
        assert_eq!(search_count(&conn, "雨", Some("Alice")).unwrap(), 2);
        assert_eq!(search_count(&conn, "雪", None).unwrap(), 0);

        // Per-chat aggregation, most hits first.
        let by_chat = search_counts_by_chat(&conn, "雨", None).unwrap();
        assert_eq!(by_chat.len(), 2);
        assert_eq!(by_chat[0].1, "Alice");
        assert_eq!(by_chat[0].2, 2);
        assert_eq!(by_chat[1].1, "Carol");
        assert_eq!(by_chat[1].2, 1);
        assert_eq!(
            by_chat.iter().map(|c| c.2).sum::<usize>(),
            search_count(&conn, "雨", None).unwrap()
        );

        // FTS5 path: snippet brackets the matched text.
        let hits = search_hits(&conn, "雨らし", None, 50).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].snippet.contains("[雨らし]"),
            "snippet: {}",
            hits[0].snippet
        );

        // Short-query LIKE path: snippet is built locally with the same markers.
        let hits = search_hits(&conn, "傘", None, 50).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].snippet.contains("[傘]"),
            "snippet: {}",
            hits[0].snippet
        );
        // Long bodies get ellipsized context around the match.
        let hits = search_hits(&conn, "駅で", None, 50).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].snippet.contains("[駅で]"), "snippet: {}", hits[0].snippet);

        // Limit applies to hits but not to the count.
        assert_eq!(search_hits(&conn, "雨", None, 2).unwrap().len(), 2);
        assert_eq!(search_count(&conn, "雨", None).unwrap(), 3);
    }
    #[test]
    fn search_modes_exact_and_fuzzy() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize(&conn).unwrap();
        let (name, messages) = crate::export::parse_export(
            "[LINE] Aliceとのトーク履歴\n2025/10/31(金)\n09:12\tBob\t明日は雨らしい\n09:13\tAlice\t明日は雨らしいから傘を持っていく\n09:14\tBob\t駅で待ち合わせ",
        )
        .unwrap();
        let chat = ChatInfo {
            chat_key: format!("export:{name}"),
            chat_name: name,
            chat_type: String::new(),
        };
        import(&mut conn, &chat, &messages).unwrap();

        // Exact: only the message whose whole body equals the query.
        let hits = search_hits_mode(&conn, "明日は雨らしい", None, 50, SearchMode::Exact).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.sender, "Bob");
        assert_eq!(
            search_count_mode(&conn, "明日は雨らしい", None, SearchMode::Exact).unwrap(),
            1
        );
        // Partial (default) still finds both bodies containing the query.
        assert_eq!(search_hits(&conn, "明日は雨らしい", None, 50).unwrap().len(), 2);

        // Fuzzy: one substitution (らしく for らしい) and one deletion
        // (明日 for 明日は) are within budget; an unrelated query is not.
        let hits = search_hits_mode(&conn, "明日は雨らしく", None, 50, SearchMode::Fuzzy).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(
            hits.iter().all(|h| h.snippet.contains('[')),
            "snippets: {:?}",
            hits.iter().map(|h| &h.snippet).collect::<Vec<_>>()
        );
        let hits = search_hits_mode(&conn, "明日雨らしい", None, 50, SearchMode::Fuzzy).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(
            search_count_mode(&conn, "明日は雨らしく", None, SearchMode::Fuzzy).unwrap(),
            2
        );
        let by_chat =
            search_counts_by_chat_mode(&conn, "明日は雨らしく", None, SearchMode::Fuzzy).unwrap();
        assert_eq!(by_chat.len(), 1);
        assert_eq!(by_chat[0].2, 2);
        assert!(
            search_hits_mode(&conn, "全然関係ない文章です", None, 50, SearchMode::Fuzzy)
                .unwrap()
                .is_empty()
        );
        // Fuzzy ordering: the exact-substring hit (distance 0) comes first.
        let hits = search_hits_mode(&conn, "明日は雨らしい", None, 50, SearchMode::Fuzzy).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].message.sender, "Bob");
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

        let all = export_messages(&conn, None).unwrap();
        let bodies: Vec<&str> = all.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["earlier", "first", "second"]);
        assert_eq!(all[1].chat_name, "Alice");

        let filtered = export_messages(&conn, Some("Alice")).unwrap();
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|m| m.chat_key == "export:Alice"));
        // Matching also works on the chat key, like the search --chat filter.
        assert_eq!(export_messages(&conn, Some("c0123")).unwrap().len(), 1);
        assert_eq!(export_messages(&conn, Some("Group")).unwrap().len(), 1);
        assert!(export_messages(&conn, Some("Nobody")).unwrap().is_empty());
    }
}

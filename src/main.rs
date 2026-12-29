mod db;
mod export;
mod model;
mod snapshot;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use model::{
    ChatInfo, Message, format_day_time, format_timestamp, format_timestamp_iso, jst_day_start_ms,
};
use rusqlite::Connection;
use serde::Serialize;
use std::{collections::BTreeMap, fs, io::Write, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "A searchable local archive for LINE chat history")]
struct Cli {
    #[arg(long, global = true, env = "LINEARK_DB", default_value = "lineark.db")]
    db: PathBuf,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    ImportExport {
        file: PathBuf,
    },
    ImportSnapshot {
        dir: PathBuf,
    },
    Search {
        query: String,
        #[arg(long)]
        chat: Option<String>,
        /// Only messages on or after this JST date (YYYY-MM-DD, inclusive)
        #[arg(long)]
        since: Option<String>,
        /// Only messages on or before this JST date (YYYY-MM-DD, inclusive)
        #[arg(long)]
        until: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, value_enum, default_value_t = SearchFormat::Text)]
        format: SearchFormat,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    Chats,
    Stats {
        /// Only messages on or after this JST date (YYYY-MM-DD, inclusive)
        #[arg(long)]
        since: Option<String>,
        /// Only messages on or before this JST date (YYYY-MM-DD, inclusive)
        #[arg(long)]
        until: Option<String>,
    },
    Export {
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long, value_enum, default_value_t = ExportFormat::Jsonl)]
        format: ExportFormat,
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum SearchFormat {
    Text,
    Json,
    Csv,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ExportFormat {
    Jsonl,
    Text,
}

#[derive(Serialize)]
struct MessageRecord<'a> {
    chat_key: &'a str,
    chat_name: &'a str,
    timestamp: String,
    sender: &'a str,
    body: &'a str,
}

impl<'a> MessageRecord<'a> {
    fn from_message(m: &'a Message) -> Self {
        Self {
            chat_key: &m.chat_key,
            chat_name: &m.chat_name,
            timestamp: format_timestamp_iso(m.ts_ms),
            sender: &m.sender,
            body: &m.body,
        }
    }
}

fn render_jsonl(messages: &[Message]) -> Result<String> {
    let mut out = String::new();
    for m in messages {
        let record = MessageRecord::from_message(m);
        out.push_str(&serde_json::to_string(&record)?);
        out.push('\n');
    }
    Ok(out)
}

#[derive(Serialize)]
struct SearchRecord<'a> {
    chat_key: &'a str,
    chat_name: &'a str,
    timestamp: String,
    sender: &'a str,
    body: &'a str,
    snippet: &'a str,
}

impl<'a> SearchRecord<'a> {
    fn from_hit(hit: &'a db::SearchHit) -> Self {
        let m = &hit.message;
        Self {
            chat_key: &m.chat_key,
            chat_name: &m.chat_name,
            timestamp: format_timestamp_iso(m.ts_ms),
            sender: &m.sender,
            body: &m.body,
            snippet: &hit.snippet,
        }
    }
}

fn render_json(hits: &[db::SearchHit]) -> Result<String> {
    let records: Vec<SearchRecord<'_>> = hits.iter().map(SearchRecord::from_hit).collect();
    let mut out = serde_json::to_string_pretty(&records)?;
    out.push('\n');
    Ok(out)
}

fn escape_csv_field(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        let mut escaped = String::with_capacity(field.len() + 2);
        escaped.push('"');
        for ch in field.chars() {
            if ch == '"' {
                escaped.push('"');
            }
            escaped.push(ch);
        }
        escaped.push('"');
        escaped
    } else {
        field.to_string()
    }
}

fn render_csv(hits: &[db::SearchHit]) -> String {
    let mut out = String::from("chat_key,chat_name,timestamp,sender,body,snippet\n");
    for hit in hits {
        let m = &hit.message;
        let timestamp = format_timestamp_iso(m.ts_ms);
        let fields = [
            m.chat_key.as_str(),
            m.chat_name.as_str(),
            timestamp.as_str(),
            m.sender.as_str(),
            m.body.as_str(),
            hit.snippet.as_str(),
        ];
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&escape_csv_field(field));
        }
        out.push('\n');
    }
    out
}

/// Header line for text search output: the total hit count, noting how many
/// are shown when `--limit` truncated the list.
fn hit_count_line(total: usize, shown: usize) -> String {
    let noun = if total == 1 { "hit" } else { "hits" };
    if shown < total {
        format!("{total} {noun} (showing {shown})\n")
    } else {
        format!("{total} {noun}\n")
    }
}

fn render_search_text(results: &db::SearchResults) -> String {
    let mut out = hit_count_line(results.total, results.hits.len());
    for hit in &results.hits {
        let m = &hit.message;
        let label = if m.chat_name.is_empty() {
            &m.chat_key
        } else {
            &m.chat_name
        };
        out.push_str(&format!(
            "{}  {}  {}: {}\n",
            format_timestamp(m.ts_ms),
            label,
            m.sender,
            hit.snippet.replace('\r', "").replace('\n', " / ")
        ));
    }
    out
}

/// LINE-export-like text: a `[LINE] <name>` header per chat, `YYYY/MM/DD`
/// headings per day, then `HH:MM<TAB>sender<TAB>body`. Bodies keep their
/// newlines, as in LINE's own exports. Chats are separated by a blank line.
///
/// Output is grouped by chat: each chat appears once, ordered by its earliest
/// message (ties by `chat_key`), with its messages oldest first inside the
/// group. `messages` is expected oldest-first, so per-chat order is stable.
fn render_text(messages: &[Message]) -> String {
    let mut groups: BTreeMap<&str, Vec<&Message>> = BTreeMap::new();
    for m in messages {
        groups.entry(m.chat_key.as_str()).or_default().push(m);
    }
    let mut groups: Vec<Vec<&Message>> = groups.into_values().collect();
    fn first<'a>(g: &'a [&'a Message]) -> Option<(i64, &'a str)> {
        g.first().map(|m| (m.ts_ms, m.chat_key.as_str()))
    }
    groups.sort_by(|a, b| first(a).cmp(&first(b)));

    let mut out = String::new();
    for (i, group) in groups.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        // A chat with no renderable timestamp still gets its header.
        let label = group
            .first()
            .map(|m| {
                if m.chat_name.is_empty() {
                    m.chat_key.as_str()
                } else {
                    m.chat_name.as_str()
                }
            })
            .unwrap_or_default();
        out.push_str(&format!("[LINE] {label}\n"));
        let mut current_day: Option<String> = None;
        for m in group {
            let Some((day, time)) = format_day_time(m.ts_ms) else {
                continue;
            };
            if current_day.as_deref() != Some(day.as_str()) {
                out.push_str(&day);
                out.push('\n');
                current_day = Some(day);
            }
            out.push_str(&format!("{time}\t{}\t{}\n", m.sender, m.body));
        }
    }
    out
}

fn write_output(out: Option<&PathBuf>, content: &str) -> Result<()> {
    match out {
        Some(path) => {
            fs::write(path, content).with_context(|| format!("writing {}", path.display()))
        }
        None => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(content.as_bytes())?;
            stdout.flush()?;
            Ok(())
        }
    }
}
/// Convert the `--since` / `--until` JST calendar dates into a
/// `[since_ms, until_ms)` timestamp range. `--until` is inclusive as a
/// calendar date, so its bound is the start of the following JST day.
fn parse_date_bounds(
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(Option<i64>, Option<i64>)> {
    let since_ms = since
        .map(|s| {
            jst_day_start_ms(s)
                .ok_or_else(|| anyhow::anyhow!("invalid --since date {s:?}: expected YYYY-MM-DD"))
        })
        .transpose()?;
    let until_day = until
        .map(|s| {
            jst_day_start_ms(s)
                .ok_or_else(|| anyhow::anyhow!("invalid --until date {s:?}: expected YYYY-MM-DD"))
        })
        .transpose()?;
    if let (Some(a), Some(b)) = (since_ms, until_day) {
        anyhow::ensure!(a <= b, "--since must not be after --until");
    }
    Ok((since_ms, until_day.map(|start| start + 86_400_000)))
}

fn date_range(first: Option<i64>, last: Option<i64>) -> String {
    match (first, last) {
        (Some(a), Some(b)) => format!("{} .. {}", format_timestamp(a), format_timestamp(b)),
        _ => "(empty)".into(),
    }
}
fn run() -> Result<()> {
    let cli = Cli::parse();
    let mut conn =
        Connection::open(&cli.db).with_context(|| format!("opening {}", cli.db.display()))?;
    db::initialize(&conn)?;
    match cli.command {
        Command::ImportExport { file } => {
            let text =
                fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            let (name, messages) = export::parse_export(&text)?;
            let chat = ChatInfo {
                chat_key: format!("export:{name}"),
                chat_name: name.clone(),
                chat_type: String::new(),
            };
            let new = db::import(&mut conn, &chat, &messages)?;
            println!(
                "imported {} messages ({new} new) into chat \"{name}\"",
                messages.len()
            );
        }
        Command::ImportSnapshot { dir } => {
            let mut files = Vec::new();
            for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
                let entry = entry?;
                if entry.file_type()?.is_file()
                    && entry.path().extension().is_some_and(|e| e == "json")
                {
                    files.push(entry.path());
                }
            }
            files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
            let (mut total, mut added, mut imported, mut skipped) = (0, 0, 0, 0);
            for file in files {
                let parsed = fs::read_to_string(&file)
                    .map_err(anyhow::Error::from)
                    .and_then(|text| snapshot::parse_snapshot(&text));
                match parsed {
                    Ok((chat, messages)) => {
                        let new = db::import(&mut conn, &chat, &messages)
                            .with_context(|| format!("importing {}", file.display()))?;
                        println!(
                            "{}: imported {} messages ({new} new) into chat \"{}\"",
                            file.display(),
                            messages.len(),
                            chat.chat_name
                        );
                        total += messages.len();
                        added += new;
                        imported += 1;
                    }
                    Err(err) => {
                        eprintln!("warning: {}: {err:#}", file.display());
                        skipped += 1;
                    }
                }
            }
            println!(
                "imported {total} messages ({added} new) from {imported} files; {skipped} skipped"
            );
        }
        Command::Search {
            query,
            chat,
            since,
            until,
            limit,
            format,
            out,
        } => {
            let (since_ms, until_ms) = parse_date_bounds(since.as_deref(), until.as_deref())?;
            let results =
                db::search_hits(&conn, &query, chat.as_deref(), since_ms, until_ms, limit)?;
            let content = match format {
                SearchFormat::Text => render_search_text(&results),
                SearchFormat::Json => render_json(&results.hits)?,
                SearchFormat::Csv => render_csv(&results.hits),
            };
            write_output(out.as_ref(), &content)?;
        }
        Command::Chats => {
            let mut stmt = conn.prepare("SELECT c.chat_key,c.chat_name,count(m.id),min(m.ts_ms),max(m.ts_ms) FROM chats c LEFT JOIN messages m USING(chat_key) GROUP BY c.chat_key ORDER BY max(m.ts_ms) DESC,c.chat_key")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let name: String = row.get(1)?;
                let count: i64 = row.get(2)?;
                println!(
                    "{}\t{count}\t{}",
                    if name.is_empty() { key } else { name },
                    date_range(row.get(3)?, row.get(4)?)
                );
            }
        }
        Command::Stats { since, until } => {
            let (since_ms, until_ms) = parse_date_bounds(since.as_deref(), until.as_deref())?;
            // Same `[since_ms, until_ms)` range as search/export: `:since` is
            // inclusive, `:until` is exclusive (start of the next JST day).
            const RANGE: &str =
                "(:since IS NULL OR ts_ms >= :since) AND (:until IS NULL OR ts_ms < :until)";
            let (total, first, last): (i64, Option<i64>, Option<i64>) = conn.query_row(
                &format!("SELECT count(*),min(ts_ms),max(ts_ms) FROM messages WHERE {RANGE}"),
                rusqlite::named_params! { ":since": since_ms, ":until": until_ms },
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            // Unfiltered, `chats` counts every known chat (even empty ones);
            // filtered, it counts the chats that have messages in the range.
            let chats: i64 = if since_ms.is_none() && until_ms.is_none() {
                conn.query_row("SELECT count(*) FROM chats", [], |r| r.get(0))?
            } else {
                conn.query_row(
                    &format!("SELECT count(DISTINCT chat_key) FROM messages WHERE {RANGE}"),
                    rusqlite::named_params! { ":since": since_ms, ":until": until_ms },
                    |r| r.get(0),
                )?
            };
            println!(
                "messages: {total}\nchats: {chats}\ndate range: {}",
                date_range(first, last)
            );
            for source in ["export", "snapshot"] {
                let count: i64 = conn.query_row(
                    &format!("SELECT count(*) FROM messages WHERE source=:source AND {RANGE}"),
                    rusqlite::named_params! {
                        ":source": source, ":since": since_ms, ":until": until_ms
                    },
                    |r| r.get(0),
                )?;
                println!("{source}: {count}");
            }
        }
        Command::Export {
            chat,
            since,
            until,
            format,
            out,
        } => {
            let (since_ms, until_ms) = parse_date_bounds(since.as_deref(), until.as_deref())?;
            let messages = db::export_messages(&conn, chat.as_deref(), since_ms, until_ms)?;
            let content = match format {
                ExportFormat::Jsonl => render_jsonl(&messages)?,
                ExportFormat::Text => render_text(&messages),
            };
            write_output(out.as_ref(), &content)?;
        }
    }
    Ok(())
}
fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_message(body: &str) -> Message {
        Message {
            chat_key: "export:Alice".into(),
            chat_name: "Alice".into(),
            ts_ms: 1_761_869_520_000, // 2025-10-31 09:12 JST
            sender: "Bob".into(),
            body: body.into(),
            source: "export".into(),
            source_id: None,
        }
    }

    fn sample_hit(body: &str) -> db::SearchHit {
        db::SearchHit {
            message: sample_message(body),
            snippet: db::make_snippet(body, "明日は"),
        }
    }

    #[test]
    fn render_json_empty_and_messages() {
        assert_eq!(render_json(&[]).unwrap(), "[]\n");
        let hits = vec![sample_hit("明日は雨らしい\n続き")];
        let json = render_json(&hits).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["chat_key"], "export:Alice");
        assert_eq!(arr[0]["chat_name"], "Alice");
        assert_eq!(arr[0]["timestamp"], "2025-10-31T09:12:00+09:00");
        assert_eq!(arr[0]["sender"], "Bob");
        assert_eq!(arr[0]["body"], "明日は雨らしい\n続き");
        assert_eq!(arr[0]["snippet"], "[明日は]雨らしい\n続き");
    }

    #[test]
    fn parse_date_bounds_uses_inclusive_jst_dates() {
        assert_eq!(parse_date_bounds(None, None).unwrap(), (None, None));
        let start = jst_day_start_ms("2025-10-31").unwrap();
        assert_eq!(
            parse_date_bounds(Some("2025-10-31"), None).unwrap(),
            (Some(start), None)
        );
        // --until covers the whole JST day: bound is the next day's start.
        assert_eq!(
            parse_date_bounds(None, Some("2025-10-31")).unwrap(),
            (None, Some(start + 86_400_000))
        );
        assert_eq!(
            parse_date_bounds(Some("2025-10-31"), Some("2025-10-31")).unwrap(),
            (Some(start), Some(start + 86_400_000))
        );
        assert!(parse_date_bounds(Some("2025-11-01"), Some("2025-10-31")).is_err());
        assert!(parse_date_bounds(Some("2025-13-01"), None).is_err());
        assert!(parse_date_bounds(None, Some("31/10/2025")).is_err());
    }

    #[test]
    fn hit_count_line_reports_total_and_shown() {
        assert_eq!(hit_count_line(0, 0), "0 hits\n");
        assert_eq!(hit_count_line(1, 1), "1 hit\n");
        assert_eq!(hit_count_line(3, 3), "3 hits\n");
        assert_eq!(hit_count_line(3, 1), "3 hits (showing 1)\n");
    }

    #[test]
    fn render_search_text_has_count_header_and_snippet() {
        let results = db::SearchResults {
            total: 2,
            hits: vec![sample_hit("明日は雨らしい\n続き")],
        };
        assert_eq!(
            render_search_text(&results),
            "2 hits (showing 1)\n2025-10-31 09:12  Alice  Bob: [明日は]雨らしい / 続き\n"
        );
    }

    #[test]
    fn escape_csv_field_handles_special_chars() {
        assert_eq!(escape_csv_field(""), "");
        assert_eq!(escape_csv_field("plain"), "plain");
        assert_eq!(escape_csv_field("a,b"), "\"a,b\"");
        assert_eq!(escape_csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(escape_csv_field("line1\nline2"), "\"line1\nline2\"");
        assert_eq!(escape_csv_field("line1\r\nline2"), "\"line1\r\nline2\"");
    }

    #[test]
    fn render_csv_empty_and_escaped_fields() {
        assert_eq!(
            render_csv(&[]),
            "chat_key,chat_name,timestamp,sender,body,snippet\n"
        );
        let mut hit = sample_hit("hello, \"world\"\nnext line");
        hit.message.chat_name = "Alice, Inc.".into();
        hit.snippet = "hello, \"world\"".into();
        let csv = render_csv(&[hit]);
        assert_eq!(
            csv,
            "chat_key,chat_name,timestamp,sender,body,snippet\nexport:Alice,\"Alice, Inc.\",2025-10-31T09:12:00+09:00,Bob,\"hello, \"\"world\"\"\nnext line\",\"hello, \"\"world\"\"\"\n"
        );
    }
}

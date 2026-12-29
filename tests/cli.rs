use std::{fs, process::Command};

#[test]
fn local_archive_workflow() {
    let dir = std::env::temp_dir().join(format!("lineark-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("archive.db");
    let export = dir.join("fictional.txt");
    fs::write(
        &export,
        "[LINE] Aliceとのトーク履歴\n2025/10/31(金)\n09:12\tBob\t明日は雨らしい\n続き",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_lineark"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    assert!(run(&["import-export", export.to_str().unwrap()]).contains("1 messages (1 new)"));
    assert!(run(&["import-export", export.to_str().unwrap()]).contains("(0 new)"));
    assert_eq!(
        run(&["search", "明日は"]),
        "1 hit\n2025-10-31 09:12  Alice  Bob: [明日は]雨らしい / 続き\n"
    );
    // The header reports the total before --limit is applied.
    assert_eq!(
        run(&["search", "明日は", "--limit", "0"]),
        "1 hit (showing 0)\n"
    );
    assert!(run(&["chats"]).starts_with("Alice\t1\t2025-10-31 09:12"));
    let snapshots = dir.join("snapshots");
    fs::create_dir_all(&snapshots).unwrap();
    fs::write(snapshots.join("a.json"), "invalid JSON").unwrap();
    fs::write(snapshots.join("b.json"), r#"{"chat":{"mid":"c0123abcd","name":"Fictional Group","type":"GROUP"},"messages":[{"id":"1","from":"u0123abcd","contentType":"IMAGE","text":null,"createdTime":1761869520000}]}"#).unwrap();
    let summary = run(&["import-snapshot", snapshots.to_str().unwrap()]);
    assert!(summary.contains("from 1 files; 1 skipped"));
    let stats = run(&["stats"]);
    assert!(stats.contains("messages: 2\nchats: 2"));
    assert!(stats.contains("export: 1\nsnapshot: 1"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn export_since_until_filters_by_jst_date() {
    let dir = std::env::temp_dir().join(format!("lineark-export-dates-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("archive.db");
    let run = |args: &[&str]| {
        let result = export_output(&db, args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let alice = dir.join("alice.txt");
    fs::write(
        &alice,
        "[LINE] Aliceとのトーク履歴\n2025/10/30(木)\n23:59\tBob\t前日\n2025/10/31(金)\n00:00\tBob\t当日\n2025/11/01(土)\n00:00\tBob\t翌日",
    )
    .unwrap();
    run(&["import-export", alice.to_str().unwrap()]);

    let bodies = |out: &str| -> Vec<String> {
        out.lines()
            .filter_map(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .and_then(|v| v["body"].as_str().map(str::to_owned))
            })
            .collect()
    };
    // Both bounds inclusive as JST calendar dates.
    assert_eq!(
        bodies(&run(&[
            "export",
            "--since",
            "2025-10-31",
            "--until",
            "2025-10-31"
        ])),
        ["当日"]
    );
    // Open-ended bounds and no filter.
    assert_eq!(
        bodies(&run(&["export", "--since", "2025-10-31"])),
        ["当日", "翌日"]
    );
    assert_eq!(
        bodies(&run(&["export", "--until", "2025-10-31"])),
        ["前日", "当日"]
    );
    assert_eq!(bodies(&run(&["export"])).len(), 3);
    // Invalid dates and a reversed range fail with a clear error.
    for args in [
        vec!["export", "--since", "2025-13-01"],
        vec!["export", "--until", "31/10/2025"],
        vec!["export", "--since", "2025-11-01", "--until", "2025-10-31"],
    ] {
        let bad = export_output(&db, &args);
        assert!(!bad.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&bad.stderr).contains("error:"),
            "{args:?}"
        );
    }

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stats_since_until_filters_by_jst_date() {
    let dir = std::env::temp_dir().join(format!("lineark-stats-dates-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("archive.db");
    let run = |args: &[&str]| {
        let result = export_output(&db, args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let alice = dir.join("alice.txt");
    fs::write(
        &alice,
        "[LINE] Aliceとのトーク履歴\n2025/10/30(木)\n23:59\tBob\t前日\n2025/10/31(金)\n00:00\tBob\t当日\n2025/11/01(土)\n00:00\tBob\t翌日",
    )
    .unwrap();
    let bob = dir.join("bob.txt");
    fs::write(
        &bob,
        "[LINE] Bobとのトーク履歴\n2025/10/31(金)\n12:00\tAlice\t当日その2",
    )
    .unwrap();
    run(&["import-export", alice.to_str().unwrap()]);
    run(&["import-export", bob.to_str().unwrap()]);

    // Unfiltered stats cover everything.
    let all = run(&["stats"]);
    assert!(all.contains("messages: 4\nchats: 2"), "{all}");
    assert!(all.contains("export: 4\nsnapshot: 0"), "{all}");

    // Both bounds inclusive as JST calendar dates: only the 10/31 messages,
    // spanning both chats, and the date range shrinks to that day.
    let day = run(&["stats", "--since", "2025-10-31", "--until", "2025-10-31"]);
    assert!(day.contains("messages: 2\nchats: 2"), "{day}");
    assert!(
        day.contains("date range: 2025-10-31 00:00 .. 2025-10-31 12:00"),
        "{day}"
    );
    assert!(day.contains("export: 2\nsnapshot: 0"), "{day}");

    // Open-ended bounds.
    let from = run(&["stats", "--since", "2025-10-31"]);
    assert!(from.contains("messages: 3\nchats: 2"), "{from}");
    let to = run(&["stats", "--until", "2025-10-30"]);
    assert!(to.contains("messages: 1\nchats: 1"), "{to}");

    // A range with no messages reports an empty date range.
    let empty = run(&["stats", "--since", "2026-01-01"]);
    assert!(empty.contains("messages: 0\nchats: 0"), "{empty}");
    assert!(empty.contains("date range: (empty)"), "{empty}");

    // Invalid dates and a reversed range fail with a clear error.
    for args in [
        vec!["stats", "--since", "2025-13-01"],
        vec!["stats", "--until", "31/10/2025"],
        vec!["stats", "--since", "2025-11-01", "--until", "2025-10-31"],
    ] {
        let bad = export_output(&db, &args);
        assert!(!bad.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&bad.stderr).contains("error:"),
            "{args:?}"
        );
    }

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn search_since_until_filters_by_jst_date() {
    let dir = std::env::temp_dir().join(format!("lineark-search-dates-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("archive.db");
    let run = |args: &[&str]| {
        let result = export_output(&db, args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let alice = dir.join("alice.txt");
    fs::write(
        &alice,
        "[LINE] Aliceとのトーク履歴\n2025/10/30(木)\n23:59\tBob\t明日は前日\n2025/10/31(金)\n00:00\tBob\t明日は当日\n2025/11/01(土)\n00:00\tBob\t明日は翌日",
    )
    .unwrap();
    run(&["import-export", alice.to_str().unwrap()]);

    // Both bounds inclusive as JST calendar dates.
    assert_eq!(
        run(&[
            "search",
            "明日は",
            "--since",
            "2025-10-31",
            "--until",
            "2025-10-31"
        ]),
        "1 hit\n2025-10-31 00:00  Alice  Bob: [明日は]当日\n"
    );
    // Open-ended bounds.
    assert!(run(&["search", "明日は", "--since", "2025-10-31"]).starts_with("2 hits\n"));
    assert!(run(&["search", "明日は", "--until", "2025-10-31"]).starts_with("2 hits\n"));
    assert!(run(&["search", "明日は"]).starts_with("3 hits\n"));
    // The date filter composes with --chat, --limit and --format json.
    let json = run(&[
        "search",
        "明日は",
        "--chat",
        "Alice",
        "--since",
        "2025-10-31",
        "--limit",
        "1",
        "--format",
        "json",
    ]);
    let records: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["timestamp"], "2025-10-31T00:00:00+09:00");

    // Invalid dates and a reversed range fail with a clear error.
    for args in [
        vec!["search", "明日は", "--since", "2025-13-01"],
        vec!["search", "明日は", "--until", "31/10/2025"],
        vec![
            "search",
            "明日は",
            "--since",
            "2025-11-01",
            "--until",
            "2025-10-31",
        ],
    ] {
        let bad = export_output(&db, &args);
        assert!(!bad.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&bad.stderr).contains("error:"),
            "{args:?}"
        );
    }

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn export_text_groups_interleaved_chats() {
    let dir = std::env::temp_dir().join(format!("lineark-export-group-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("archive.db");
    let run = |args: &[&str]| {
        let result = export_output(&db, args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    // Alice and Bob alternate in time; Bob has the earliest message.
    let alice = dir.join("alice.txt");
    fs::write(
        &alice,
        "[LINE] Aliceとのトーク履歴\n2025/10/31(金)\n09:00\tBob\ta1\n2025/11/01(土)\n12:00\tAlice\ta3",
    )
    .unwrap();
    let bob = dir.join("bob.txt");
    fs::write(
        &bob,
        "[LINE] Bobとのトーク履歴\n2025/10/30(木)\n08:00\tAlice\tb1\n2025/10/31(金)\n10:00\tBob\tb2",
    )
    .unwrap();
    run(&["import-export", alice.to_str().unwrap()]);
    run(&["import-export", bob.to_str().unwrap()]);

    let text = run(&["export", "--format", "text"]);
    assert_eq!(
        text,
        "[LINE] Bob\n2025/10/30\n08:00\tAlice\tb1\n2025/10/31\n10:00\tBob\tb2\n\n[LINE] Alice\n2025/10/31\n09:00\tBob\ta1\n2025/11/01\n12:00\tAlice\ta3\n"
    );
    assert_eq!(text.matches("[LINE] Alice\n").count(), 1);
    assert_eq!(text.matches("[LINE] Bob\n").count(), 1);

    // JSONL stays a single global oldest-first stream.
    let timestamps: Vec<String> = run(&["export"])
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["timestamp"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        timestamps,
        [
            "2025-10-30T08:00:00+09:00",
            "2025-10-31T09:00:00+09:00",
            "2025-10-31T10:00:00+09:00",
            "2025-11-01T12:00:00+09:00",
        ]
    );

    fs::remove_dir_all(dir).unwrap();
}

fn export_output(db: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_lineark"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn export_jsonl_text_and_filters() {
    let dir = std::env::temp_dir().join(format!("lineark-export-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("archive.db");
    let run = |args: &[&str]| {
        let result = export_output(&db, args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    let alice = dir.join("alice.txt");
    fs::write(
        &alice,
        "[LINE] Aliceとのトーク履歴\n2025/10/31(金)\n21:40\tBob\tおはよう\n続き\n2025/11/01(土)\n08:00\tAlice\t[写真]",
    )
    .unwrap();
    let group = dir.join("group.txt");
    fs::write(
        &group,
        "[LINE] Fictional Groupのトーク履歴\n2025/10/30(木)\n09:12\tCarol\thello",
    )
    .unwrap();
    run(&["import-export", alice.to_str().unwrap()]);
    run(&["import-export", group.to_str().unwrap()]);

    // (a) JSONL: one object per line, exact keys, oldest first across chats.
    let jsonl = run(&["export"]);
    let records: Vec<serde_json::Value> = jsonl
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 3);
    let keys: Vec<&str> = records[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        ["body", "chat_key", "chat_name", "sender", "timestamp"]
    );
    assert_eq!(records[0]["chat_key"], "export:Fictional Group");
    assert_eq!(records[0]["chat_name"], "Fictional Group");
    assert_eq!(records[0]["timestamp"], "2025-10-30T09:12:00+09:00");
    assert_eq!(records[0]["sender"], "Carol");
    assert_eq!(records[0]["body"], "hello");
    assert_eq!(records[1]["chat_name"], "Alice");
    assert_eq!(records[1]["timestamp"], "2025-10-31T21:40:00+09:00");
    assert_eq!(records[1]["body"], "おはよう\n続き");
    assert_eq!(records[2]["timestamp"], "2025-11-01T08:00:00+09:00");

    // (b) --chat filters by name or key substring.
    let alice_only: Vec<serde_json::Value> = run(&["export", "--chat", "Alice"])
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(alice_only.len(), 2);
    assert!(alice_only.iter().all(|r| r["chat_key"] == "export:Alice"));
    assert_eq!(run(&["export", "--chat", "Fictional"]).lines().count(), 1);
    assert_eq!(run(&["export", "--chat", "Nobody"]), "");

    // (c) Text format: header, date heading, tab-separated lines.
    let text = run(&["export", "--format", "text", "--chat", "Alice"]);
    assert_eq!(
        text,
        "[LINE] Alice\n2025/10/31\n21:40\tBob\tおはよう\n続き\n2025/11/01\n08:00\tAlice\t[写真]\n"
    );
    // Grouped by chat, chats ordered by earliest message: Fictional Group
    // (10/30) first, then Alice, whose messages stay oldest-first.
    let all_text = run(&["export", "--format", "text"]);
    assert_eq!(
        all_text,
        "[LINE] Fictional Group\n2025/10/30\n09:12\tCarol\thello\n\n[LINE] Alice\n2025/10/31\n21:40\tBob\tおはよう\n続き\n2025/11/01\n08:00\tAlice\t[写真]\n"
    );
    assert_eq!(all_text.matches("[LINE] ").count(), 2);

    // --out writes the file instead of stdout.
    let out = dir.join("out.jsonl");
    assert_eq!(run(&["export", "--out", out.to_str().unwrap()]), "");
    assert_eq!(fs::read_to_string(&out).unwrap(), jsonl);

    // Invalid --format is rejected by clap.
    let bad = export_output(&db, &["export", "--format", "csv"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("invalid value 'csv'"));

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn search_export_json_and_csv() {
    let dir = std::env::temp_dir().join(format!("lineark-search-export-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("archive.db");
    let run = |args: &[&str]| {
        let result = export_output(&db, args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };

    let alice = dir.join("alice.txt");
    fs::write(
        &alice,
        "[LINE] Aliceとのトーク履歴\n2025/10/31(金)\n09:12\tBob\t明日は雨, \"傘\"が必要\n続き\n2025/11/01(土)\n10:00\tAlice\t明日は晴れ",
    )
    .unwrap();
    let bob = dir.join("bob.txt");
    fs::write(
        &bob,
        "[LINE] Bobとのトーク履歴\n2025/10/30(木)\n08:00\tCarol\t明日は予定あり",
    )
    .unwrap();
    run(&["import-export", alice.to_str().unwrap()]);
    run(&["import-export", bob.to_str().unwrap()]);

    // JSON output to stdout, oldest-first across chats.
    let json = run(&["search", "明日は", "--format", "json"]);
    let records: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0]["chat_key"], "export:Bob");
    assert_eq!(records[0]["chat_name"], "Bob");
    assert_eq!(records[0]["timestamp"], "2025-10-30T08:00:00+09:00");
    assert_eq!(records[0]["sender"], "Carol");
    assert_eq!(records[0]["body"], "明日は予定あり");
    assert_eq!(records[1]["chat_name"], "Alice");
    assert_eq!(records[1]["body"], "明日は雨, \"傘\"が必要\n続き");
    assert_eq!(records[2]["timestamp"], "2025-11-01T10:00:00+09:00");
    // Every record carries a snippet with the match wrapped in [ ].
    assert!(
        records
            .iter()
            .all(|r| r["snippet"].as_str().unwrap().contains("[明日は]"))
    );

    // --chat and --limit apply to JSON output.
    let limited: Vec<serde_json::Value> = serde_json::from_str(&run(&[
        "search",
        "明日は",
        "--chat",
        "Alice",
        "--limit",
        "1",
        "--format",
        "json",
    ]))
    .unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0]["sender"], "Bob");

    // Empty search produces an empty JSON array.
    let empty_json: Vec<serde_json::Value> =
        serde_json::from_str(&run(&["search", "存在しない語句", "--format", "json"])).unwrap();
    assert!(empty_json.is_empty());

    // CSV output to stdout with RFC 4180 quoting for commas, quotes, and newlines.
    let csv = run(&["search", "明日は", "--chat", "Alice", "--format", "csv"]);
    assert_eq!(
        csv,
        "chat_key,chat_name,timestamp,sender,body,snippet\nexport:Alice,Alice,2025-10-31T09:12:00+09:00,Bob,\"明日は雨, \"\"傘\"\"が必要\n続き\",\"[明日は]雨, \"\"傘\"\"が必要\n続き\"\nexport:Alice,Alice,2025-11-01T10:00:00+09:00,Alice,明日は晴れ,[明日は]晴れ\n"
    );

    // Empty search produces header-only CSV.
    assert_eq!(
        run(&["search", "存在しない語句", "--format", "csv"]),
        "chat_key,chat_name,timestamp,sender,body,snippet\n"
    );

    // --out writes JSON / CSV to a file and leaves stdout empty.
    let out_json = dir.join("search.json");
    assert_eq!(
        run(&[
            "search",
            "明日は",
            "--format",
            "json",
            "--out",
            out_json.to_str().unwrap()
        ]),
        ""
    );
    assert_eq!(fs::read_to_string(&out_json).unwrap(), json);

    let out_csv = dir.join("search.csv");
    assert_eq!(
        run(&[
            "search",
            "明日は",
            "--chat",
            "Alice",
            "--format",
            "csv",
            "--out",
            out_csv.to_str().unwrap()
        ]),
        ""
    );
    assert_eq!(fs::read_to_string(&out_csv).unwrap(), csv);

    // Invalid --format on search is rejected by clap.
    let bad = export_output(&db, &["search", "明日は", "--format", "yaml"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("invalid value 'yaml'"));

    fs::remove_dir_all(dir).unwrap();
}

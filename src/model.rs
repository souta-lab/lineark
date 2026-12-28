use chrono::{FixedOffset, NaiveDate, TimeZone};

#[derive(Debug, Clone)]
pub struct ChatInfo {
    pub chat_key: String,
    pub chat_name: String,
    pub chat_type: String,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub chat_key: String,
    pub chat_name: String,
    pub ts_ms: i64,
    pub sender: String,
    pub body: String,
    pub source: String,
    pub source_id: Option<String>,
}

pub fn tokyo() -> FixedOffset {
    FixedOffset::east_opt(9 * 3600).unwrap()
}

pub fn format_timestamp(ts: i64) -> String {
    tokyo()
        .timestamp_millis_opt(ts)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| format!("invalid timestamp ({ts})"))
}

/// ISO 8601 with the fixed JST offset, e.g. `2026-11-12T21:34:00+09:00`.
pub fn format_timestamp_iso(ts: i64) -> String {
    tokyo()
        .timestamp_millis_opt(ts)
        .single()
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%:z").to_string())
        .unwrap_or_else(|| format!("invalid timestamp ({ts})"))
}

/// Milliseconds at 00:00:00 JST on a `YYYY-MM-DD` calendar date.
/// JST is a fixed UTC+9 offset with no DST, so a JST day is always
/// exactly 86_400_000 ms long. Returns `None` for malformed or
/// nonexistent dates.
pub fn jst_day_start_ms(input: &str) -> Option<i64> {
    let date = NaiveDate::parse_from_str(input, "%Y-%m-%d").ok()?;
    // Reject non-canonical spellings NaiveDate would accept (e.g. 2025-1-1).
    if date.format("%Y-%m-%d").to_string() != input {
        return None;
    }
    tokyo()
        .from_local_datetime(&date.and_hms_opt(0, 0, 0)?)
        .single()
        .map(|dt| dt.timestamp_millis())
}

/// JST calendar day (`YYYY/MM/DD`) and wall-clock time (`HH:MM`) of `ts`.
pub fn format_day_time(ts: i64) -> Option<(String, String)> {
    tokyo().timestamp_millis_opt(ts).single().map(|dt| {
        (
            dt.format("%Y/%m/%d").to_string(),
            dt.format("%H:%M").to_string(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jst_day_start_ms_uses_jst_midnight() {
        let start = jst_day_start_ms("2025-10-31").unwrap();
        assert_eq!(format_timestamp_iso(start), "2025-10-31T00:00:00+09:00");
        // A JST day is a fixed 24h (no DST in UTC+9).
        assert_eq!(jst_day_start_ms("2025-11-01").unwrap() - start, 86_400_000);
        // 2025-10-30 15:00 UTC is already 2025-10-31 00:00 JST.
        assert_eq!(start, 1_761_836_400_000);
        for bad in ["2025-13-01", "2025-02-30", "2025-1-1", "31/10/2025", ""] {
            assert_eq!(jst_day_start_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn iso_timestamp_uses_jst_offset() {
        // 2025-10-31 09:12 JST
        assert_eq!(
            format_timestamp_iso(1_761_869_520_000),
            "2025-10-31T09:12:00+09:00"
        );
        // 2026-11-12 21:34 JST
        assert_eq!(
            format_timestamp_iso(1_794_486_840_000),
            "2026-11-12T21:34:00+09:00"
        );
    }
}

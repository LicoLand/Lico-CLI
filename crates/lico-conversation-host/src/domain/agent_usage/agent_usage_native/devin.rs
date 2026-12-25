//! Resolve the host's default home; Metera owns Devin's incremental usage store.

use agent_statistics::{contract::HistoryUsageSummary, window::UsageWindow};
use anyhow::Result;
use serde_json::Value;

pub(super) fn summarize(
    scan_params: &Value,
    window: &UsageWindow,
    warnings: &mut Vec<Value>,
) -> Result<HistoryUsageSummary> {
    agent_statistics::devin_usage::summarize_devin(
        scan_params,
        crate::domain::conversation::paths::home_dir,
        window,
        warnings,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;
    use std::path::Path;

    fn build_store(dir: &Path) -> Connection {
        let store = dir.join("sessions.db");
        let connection = Connection::open(&store).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE sessions(id TEXT PRIMARY KEY, model TEXT, hidden INTEGER, last_activity_at INTEGER);
                 CREATE TABLE message_nodes(row_id INTEGER PRIMARY KEY, session_id TEXT, node_id INTEGER, parent_node_id INTEGER, chat_message TEXT, created_at INTEGER);",
            )
            .unwrap();
        connection
    }

    fn insert_metric_row(
        connection: &Connection,
        row_id: i64,
        created_at: i64,
        input: i64,
        output: i64,
        cache_read: i64,
    ) {
        let chat = json!({
            "role": "assistant",
            "metadata": {
                "generation_model": "swe-2-1-medium",
                "metrics": {
                    "input_tokens": input,
                    "output_tokens": output,
                    "cache_read_tokens": cache_read,
                    "cache_creation_tokens": null
                }
            }
        });
        connection
            .execute(
                "INSERT INTO message_nodes(row_id, session_id, node_id, chat_message, created_at) VALUES(?1, 's1', ?1, ?2, ?3)",
                rusqlite::params![row_id, chat.to_string(), created_at],
            )
            .unwrap();
    }

    #[test]
    fn incremental_sync_counts_new_rows_without_double_counting() {
        let dir = std::env::temp_dir().join(format!("licoup-devin-usage-{}", uuid::Uuid::new_v4()));
        let cli = dir.join(".local/share/devin/cli");
        std::fs::create_dir_all(&cli).unwrap();
        let params = json!({"homeDir": dir, "stateRoot": dir.join("state")});
        let store = cli.join("sessions.db");
        let connection = build_store(&cli);
        connection
            .execute(
                "INSERT INTO sessions(id, model, hidden, last_activity_at) VALUES('s1', 'swe-2-1-medium', 0, 1736510400)",
                [],
            )
            .unwrap();
        // 2025-01-10T12:00:00Z
        insert_metric_row(&connection, 1, 1_736_510_400, 100, 50, 25);
        insert_metric_row(&connection, 2, 1_736_510_400, 200, 60, 0);
        drop(connection);

        let window = UsageWindow {
            start: "2025-01-01".to_owned(),
            end: "2025-01-31".to_owned(),
            days: 30,
            timezone_offset_minutes: 0,
            timezone_transitions: Vec::new(),
            now: time::OffsetDateTime::from_unix_timestamp(1_736_510_400).unwrap(),
        };
        let first = summarize(&params, &window, &mut Vec::new()).unwrap();
        assert_eq!(first.explicit_total_tokens, 100 + 50 + 25 + 200 + 60);
        assert_eq!(first.message_count, 2);

        // A second scan without new rows changes nothing.
        let second = summarize(&params, &window, &mut Vec::new()).unwrap();
        assert_eq!(second.explicit_total_tokens, first.explicit_total_tokens);

        // Appending one row only counts the increment once.
        let connection = Connection::open(&store).unwrap();
        insert_metric_row(&connection, 3, 1_736_510_400, 10, 5, 0);
        drop(connection);
        let third = summarize(&params, &window, &mut Vec::new()).unwrap();
        assert_eq!(
            third.explicit_total_tokens,
            first.explicit_total_tokens + 15
        );
        assert_eq!(third.message_count, 3);
        assert!(third.daily_usage.contains_key("2025-01-10"));

        std::fs::remove_dir_all(dir).unwrap();
    }
}

use super::*;

pub(super) fn is_append_source(adapter: HistoryAdapter, path: &Path) -> bool {
    adapter != HistoryAdapter::DeepSeekHarness && is_append_format(path)
}

pub(super) fn can_append(
    adapter: HistoryAdapter,
    path: &Path,
    previous: &CachedSource,
    metadata: &SourceMetadata,
) -> bool {
    is_append_source(adapter, path)
        && previous.file_id.is_some()
        && previous.file_id == metadata.file_id
        && metadata.size > previous.size
        && previous.parsed_bytes <= previous.size
        && append_guard_matches(path, previous.size, &previous.append_guard)
}

pub(super) fn has_sealed_session_today(source: &CachedSource, calendar: &UsageWindow) -> bool {
    matches!(source.migration_state, 2 | 3)
        && source
            .snapshot_cursor
            .as_ref()
            .is_some_and(|cursor| cursor.day == calendar.end && cursor.session_count > 0)
}

pub(super) fn plan_source_migration(
    adapter: HistoryAdapter,
    path: &Path,
    source_kind: &str,
    previous: &CachedSource,
    calendar: &UsageWindow,
    deepseek_reader: &mut deepseek::Reader,
) -> Result<(PlannedSourceAction, SourceMetadata)> {
    let append_format = is_append_source(adapter, path);
    for _ in 0..2 {
        let before =
            source_metadata(path).context("native usage migration source metadata failed")?;
        let same_file = previous.file_id.is_some() && previous.file_id == before.file_id;
        let prefix = if append_format
            && same_file
            && previous.parsed_bytes <= previous.size
            && before.size >= previous.size
            && append_guard_matches(path, previous.size, &previous.append_guard)
        {
            parse_append_prefix(
                adapter,
                path,
                previous.parsed_bytes,
                &calendar.all_history(),
            )
            .ok()
        } else {
            None
        };
        let complete = if append_format {
            prefix.is_some()
        } else {
            same_file && source_unchanged(previous, &before)
        };
        let (baseline, tail) = if let Some(prefix) = prefix {
            let tail = parse_append_source(
                adapter,
                path,
                previous.parsed_bytes,
                calendar,
                previous.session_count > 0 || has_sealed_session_today(previous, calendar),
                prefix.request_context.clone(),
            )?;
            (prefix, Some(Box::new(tail)))
        } else if append_format {
            (
                parse_append_source(
                    adapter,
                    path,
                    0,
                    &calendar.all_history(),
                    true,
                    Default::default(),
                )?,
                None,
            )
        } else {
            let metadata = fs::metadata(path)?;
            (
                if adapter == HistoryAdapter::DeepSeekHarness {
                    deepseek_reader.parse(path, metadata.len(), calendar)?
                } else {
                    parse_snapshot_source(adapter, path, source_kind, &metadata, calendar)?
                },
                None,
            )
        };
        let guard = if append_format {
            append_guard(path, before.size)?
        } else {
            String::new()
        };
        if source_metadata(path).as_ref() == Some(&before) {
            return Ok((
                PlannedSourceAction::Migrate {
                    baseline: Box::new(baseline),
                    tail,
                    complete,
                    append_format,
                    append_guard: guard,
                },
                before,
            ));
        }
    }
    anyhow::bail!("native usage source changed while migrating")
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_source_migration(
    statements: &mut RefreshStatements<'_>,
    scope_key: &str,
    source_key: &str,
    metadata: &SourceMetadata,
    previous: &CachedSource,
    mut baseline: ParseResult,
    mut tail: Option<ParseResult>,
    complete: bool,
    append_format: bool,
    append_guard: &str,
    calendar: &UsageWindow,
) -> Result<()> {
    let complete = complete
        && cursor_covers_old_sessions(
            statements,
            scope_key,
            source_key,
            &baseline.cumulative_snapshots,
        )?;
    if !previous.sealed {
        statements.seal(scope_key, source_key, previous.session_count)?;
    }
    if !complete && let Some(tail) = tail.take() {
        baseline
            .cumulative_snapshots
            .extend(tail.cumulative_snapshots);
        baseline.parsed_bytes = tail.parsed_bytes;
        baseline.request_context = tail.request_context;
    }
    initialize_cumulative_cursor(
        statements,
        scope_key,
        source_key,
        &baseline.cumulative_snapshots,
    )?;
    let snapshot_cursor = if append_format {
        SnapshotCursor::capture(
            &HistoryUsageSummary {
                session_count: previous.session_count,
                ..Default::default()
            },
            calendar,
        )
    } else {
        snapshot_cursor_for(&baseline, calendar)
    };
    let mut session_count = 0;
    if let Some(mut tail) = tail {
        let watermarked_sessions = apply_cumulative_watermarks(
            statements,
            scope_key,
            source_key,
            calendar,
            &tail.cumulative_snapshots,
            WatermarkProjection::AppendDelta,
            &mut tail.summary,
        )?;
        if previous.session_count == 0 && !has_sealed_session_today(previous, calendar) {
            session_count = tail
                .summary
                .session_count
                .saturating_add(watermarked_sessions);
        }
        statements.add_rollup(scope_key, source_key, &tail.summary)?;
        baseline.parsed_bytes = tail.parsed_bytes;
        baseline.request_context = tail.request_context;
    }
    statements.save_source(
        scope_key,
        source_key,
        metadata,
        baseline.parsed_bytes,
        append_guard,
        session_count,
        &baseline.request_context,
    )?;
    statements.save_snapshot_cursor(scope_key, source_key, &snapshot_cursor)?;
    let gap = !complete || matches!(previous.migration_state, 3 | 5);
    statements.save_migration_state(
        scope_key,
        source_key,
        if append_format {
            if gap { 3 } else { 2 }
        } else if gap {
            5
        } else {
            4
        },
    )?;
    if source_is_closed(metadata, calendar) {
        statements.seal(scope_key, source_key, session_count)?;
    }
    Ok(())
}

pub(super) fn snapshot_cursor_for(parsed: &ParseResult, calendar: &UsageWindow) -> SnapshotCursor {
    let mut cursor = SnapshotCursor::capture(&parsed.summary, calendar);
    let cumulative_sessions = parsed
        .cumulative_snapshots
        .iter()
        .filter(|snapshot| snapshot.projects_usage && calendar.contains(&snapshot.observed_day))
        .map(|snapshot| snapshot.session_key.as_str())
        .collect::<BTreeSet<_>>();
    cursor.session_count = cursor
        .session_count
        .saturating_add(cumulative_sessions.len() as u64);
    cursor
}

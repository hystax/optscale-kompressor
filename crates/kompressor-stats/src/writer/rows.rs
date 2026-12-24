//! One insert per kind of event.

use rusqlite::{Connection, params};

use crate::error::StatsError;
use crate::events::{OptimizationEvent, ProtectedRefEvent, ProxyRequestEvent, RetrievalEvent};

pub(super) fn insert_optimization(
    conn: &Connection,
    e: &OptimizationEvent,
) -> Result<(), StatsError> {
    let content_types = serde_json::to_string(&e.content_types)?;
    let protected = serde_json::to_string(&e.protected_by_reason)?;
    let skipped = serde_json::to_string(&e.skipped_by_reason)?;
    let skipped_tokens = serde_json::to_string(&e.skipped_tokens_by_reason)?;
    conn.prepare_cached(
        "INSERT INTO optimization_events (
            time_ms, tenant, request_id, surface, api_family, model, provider, mode,
            tokens_in, tokens_out, chars_in, chars_out,
            messages_total, messages_compressed, messages_skipped,
            refs_emitted, ref_bytes_emitted, content_types, protected_by_reason, engine_ms,
            outcome, skipped_by_reason, frozen_messages, skipped_tokens_by_reason)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
    )?
    .execute(params![
        e.time_ms,
        e.tenant,
        e.request_id,
        e.surface.as_str(),
        e.api_family,
        e.model,
        e.provider,
        e.mode.as_str(),
        i64::from(e.tokens_in),
        i64::from(e.tokens_out),
        // SQLite integers are signed 64-bit; a u64 character count that did not
        // fit would mean a single request carried eight exabytes of text
        e.chars_in as i64,
        e.chars_out as i64,
        i64::from(e.messages_total),
        i64::from(e.messages_compressed),
        i64::from(e.messages_skipped),
        i64::from(e.refs_emitted),
        e.ref_bytes_emitted as i64,
        content_types,
        protected,
        e.engine_ms,
        e.outcome.as_deref(),
        skipped,
        e.frozen_messages,
        skipped_tokens,
    ])?;
    Ok(())
}

pub(super) fn insert_retrieval(conn: &Connection, e: &RetrievalEvent) -> Result<(), StatsError> {
    conn.prepare_cached(
        "INSERT INTO retrieval_events (
            time_ms, tenant, request_id, surface, \"ref\", found, expired, ranged,
            fragment_bytes, fragment_chars, fragment_tokens, returned_chars, returned_tokens,
            withheld, context_json, range_status)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
    )?
    .execute(params![
        e.time_ms,
        e.tenant,
        e.request_id,
        e.surface.as_str(),
        e.reference,
        i64::from(e.found),
        i64::from(e.expired),
        i64::from(e.ranged),
        e.fragment_bytes as i64,
        e.fragment_chars as i64,
        i64::from(e.fragment_tokens),
        e.returned_chars as i64,
        i64::from(e.returned_tokens),
        i64::from(e.withheld),
        e.context.as_ref().map(serde_json::to_string).transpose()?,
        e.range_status,
    ])?;
    Ok(())
}

pub(super) fn insert_protected(conn: &Connection, e: &ProtectedRefEvent) -> Result<(), StatsError> {
    let refs = serde_json::to_string(&e.refs)?;
    let reasons = serde_json::to_string(&e.reasons)?;
    conn.prepare_cached(
        "INSERT INTO protected_ref_events (
            time_ms, tenant, request_id, refs, refs_total, reasons, messages, touched)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
    )?
    .execute(params![
        e.time_ms,
        e.tenant,
        e.request_id,
        refs,
        e.refs.len() as i64,
        reasons,
        i64::from(e.messages),
        i64::from(e.touched),
    ])?;
    Ok(())
}

pub(super) fn insert_context(
    conn: &Connection,
    tenant: &str,
    request_id: &str,
    time: i64,
    model: Option<&str>,
    mode: Option<&str>,
    context: Option<&crate::context::RunContext>,
) -> Result<(), StatsError> {
    let json = context.map(serde_json::to_string).transpose()?;
    conn.prepare_cached("INSERT INTO request_context(tenant,request_id,time_ms,model,mode,context) VALUES (?1,?2,?3,?4,?5,?6)
    ON CONFLICT(tenant,request_id) DO UPDATE SET model=coalesce(excluded.model,request_context.model),mode=coalesce(excluded.mode,request_context.mode),context=coalesce(request_context.context,excluded.context)")?.execute(params![tenant,request_id,time,model,mode,json])?;
    Ok(())
}

pub(super) fn insert_proxy(conn: &Connection, e: &ProxyRequestEvent) -> Result<(), StatsError> {
    conn.prepare_cached(
        "INSERT INTO proxy_requests (
            time_ms, tenant, request_id, api_family, model, upstream, status, stream,
            prompt_tokens, completion_tokens, cache_read_tokens, cache_write_tokens,
            shadow_prompt_tokens, retrieve_rounds, retrieve_tokens_injected,
            upstream_ms, total_ms, error, conversation, strip_usage, cache_write_1h_tokens,
            keep_warm, timing_json, prefix_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
    )?
    .execute(params![
        e.time_ms,
        e.tenant,
        e.request_id,
        e.api_family,
        e.model,
        e.upstream,
        e.status.map(i64::from),
        i64::from(e.stream),
        e.prompt_tokens.map(i64::from),
        e.completion_tokens.map(i64::from),
        e.cache_read_tokens.map(i64::from),
        e.cache_write_tokens.map(i64::from),
        e.shadow_prompt_tokens.map(i64::from),
        i64::from(e.retrieve_rounds),
        i64::from(e.retrieve_tokens_injected),
        e.upstream_ms,
        e.total_ms,
        e.error,
        e.conversation,
        i64::from(e.strip_usage),
        e.cache_write_1h_tokens.map(i64::from),
        i64::from(e.keep_warm),
        e.timing.as_ref().map(serde_json::to_string).transpose()?,
        e.prefix.as_ref().map(serde_json::to_string).transpose()?,
    ])?;
    // `compression_event_id` stays NULL. The rowid it would point at may not
    // exist yet — the proxy can finish a request before the compression event
    // it queued has been committed — and every query that needs the link uses
    // `request_id`, which both rows carry from the start.
    Ok(())
}

/// File one backup. Shared by the writer and by [`record_backup`].
pub(super) fn insert_backup(
    conn: &rusqlite::Connection,
    event: &crate::events::BackupEvent,
) -> Result<(), StatsError> {
    conn.prepare_cached(
        "INSERT INTO backups (time_ms, origin, destination, bytes, databases, ok, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        event.time_ms,
        event.origin,
        event.destination,
        event.bytes,
        event.databases,
        event.ok,
        event.error,
    ])?;
    Ok(())
}

/// Record a backup straight into the statistics database at `path`, for a
/// process that has no writer of its own: `kompressor backup`.
///
/// Returns whether it was recorded. A database that is not there is not
/// created for the sake of one row, and one that has not been migrated this
/// far is left alone — a backup must not be what upgrades the schema under a
/// running service. Either is `Ok(false)`: the backup itself succeeded, and
/// the caller says the record could not be kept.
pub fn record_backup(
    path: &std::path::Path,
    event: &crate::events::BackupEvent,
) -> Result<bool, StatsError> {
    if !path.is_file() {
        return Ok(false);
    }
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    let has_table: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'backups'",
        [],
        |row| row.get(0),
    )?;
    if has_table == 0 {
        return Ok(false);
    }
    insert_backup(&conn, event)?;
    Ok(true)
}

/// File one piece of maintenance work. Shared by the writer and by
/// [`record_maintenance`].
pub(super) fn insert_maintenance(
    conn: &rusqlite::Connection,
    event: &crate::events::MaintenanceEvent,
) -> Result<(), StatsError> {
    conn.prepare_cached(
        "INSERT INTO maintenance_events (time_ms, action, target, origin, actor, took_ms, ok,
                                         bytes_before, bytes_after, detail, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?
    .execute(params![
        event.time_ms,
        event.action,
        event.target,
        event.origin,
        event.actor,
        event.took_ms,
        event.ok,
        event.bytes_before,
        event.bytes_after,
        event.detail,
        event.error,
    ])?;
    Ok(())
}

/// Record maintenance work straight into the statistics database at `path`,
/// for a process that has no writer of its own: `kompressor db …`.
///
/// Returns whether it was recorded, under the rule [`record_backup`]
/// follows: a database that is not there, or not yet migrated this far, is
/// left alone and the answer is `Ok(false)`.
pub fn record_maintenance(
    path: &std::path::Path,
    event: &crate::events::MaintenanceEvent,
) -> Result<bool, StatsError> {
    if !path.is_file() {
        return Ok(false);
    }
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    if !crate::schema::has_table(&conn, "maintenance_events")? {
        return Ok(false);
    }
    insert_maintenance(&conn, event)?;
    Ok(true)
}

//! One session, from a moment on.

use super::StatsReader;
use crate::error::StatsError;

/// What one wrapped session did, for the line `kompressor wrap` prints as it
/// exits.
///
/// The three numbers answer three different questions and the first is the one
/// that matters: a session can be perfectly healthy and compress nothing (a
/// client that pins its whole prompt), but a session where *no request
/// arrived at all* means the agent never routed through the proxy — which is
/// the failure this exists to surface, because every other symptom of it looks
/// like success.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionOutcome {
    /// Requests the proxy relayed, across every tenant.
    pub proxy_requests: u64,
    /// Messages the engine rewrote.
    pub messages_compressed: i64,
    /// Estimated prompt tokens removed.
    pub saved_gross: i64,
    /// Tokens re-injected by retrievals, which `saved_gross` does not subtract.
    pub retrieved_tokens: i64,
}

impl SessionOutcome {
    /// `saved_gross` less what retrieval put back. May be negative.
    pub fn saved_net(&self) -> i64 {
        self.saved_gross - self.retrieved_tokens
    }
}

impl StatsReader {
    /// Everything one wrapped session needs to say what it did, from
    /// `from_ms` to now.
    ///
    /// Deliberately not scoped to a tenant. A wrap session does not know what
    /// tenant its agent will resolve to — that depends on headers the agent
    /// sends — and reporting a false zero because the rows landed under a
    /// different tenant would be worse than counting a co-tenant's traffic. If
    /// two wrap sessions share one proxy this over-counts; over-counting is the
    /// safe direction, because the alarm is on zero.
    pub fn session_since(&self, from_ms: i64) -> Result<SessionOutcome, StatsError> {
        let proxy_requests: i64 = self.conn.query_row(
            "SELECT count(*) FROM proxy_requests WHERE time_ms >= ?1",
            [from_ms],
            |row| row.get(0),
        )?;
        let (messages_compressed, saved_gross): (i64, i64) = self.conn.query_row(
            "SELECT coalesce(sum(messages_compressed), 0),
                    coalesce(sum(tokens_in - (CASE WHEN coalesce(outcome,'') = 'discarded' THEN tokens_in ELSE tokens_out END)), 0)
             FROM optimization_events WHERE time_ms >= ?1",
            [from_ms],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let retrieved_tokens: i64 = self.conn.query_row(
            &format!(
                "SELECT coalesce(sum(returned_tokens), 0)
             FROM retrieval_events WHERE time_ms >= ?1 AND found = 1 AND {}",
                self.served()
            ),
            [from_ms],
            |row| row.get(0),
        )?;
        Ok(SessionOutcome {
            proxy_requests: proxy_requests.max(0) as u64,
            messages_compressed,
            saved_gross,
            retrieved_tokens,
        })
    }
}

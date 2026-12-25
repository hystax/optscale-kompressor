//! Historical analysis. Credits and debits are aggregated before joining so
//! multiple engine events or retrievals never multiply a request's usage.
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::cache::{CacheTokens, ConversationCache, MAX_TURNS, Turn};
use crate::reader::text;
use crate::{StatsError, StatsReader};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Efficiency {
    pub conversation: Option<String>,
    pub models: Vec<String>,
    pub first_ms: i64,
    pub last_ms: i64,
    pub client_turns: u64,
    pub pings: u64,
    pub compressions: u64,
    pub saved_gross: i64,
    pub retrieved_tokens: i64,
    pub saved_net: i64,
    pub retrieval_rounds: i64,
    pub errors: u64,
    pub latency_samples: u64,
    pub latency_ms_total: f64,
    pub cache: Option<ConversationCache>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Opportunity {
    pub name: String,
    pub messages: i64,
    pub tokens: i64,
    pub requests: u64,
    pub example_request: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnalysisTurn {
    pub time_ms: i64,
    pub request_id: String,
    pub model: Option<String>,
    pub keep_warm: bool,
    pub status: Option<i64>,
    pub error: Option<String>,
    pub compressions: u64,
    pub saved_gross: i64,
    pub retrieved_tokens: i64,
    pub saved_net: i64,
    pub retrieval_rounds: i64,
    pub total_ms: Option<f64>,
    pub cache: Option<Turn>,
    pub references: Vec<String>,
    pub references_truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnalysisReport {
    pub tenant: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub conversations: Vec<Efficiency>,
    pub unattributed: Efficiency,
    pub outcomes: Vec<Opportunity>,
    pub skips: Vec<Opportunity>,
    pub breakdowns: Vec<Opportunity>,
    pub turns: Option<Vec<AnalysisTurn>>,
    pub turns_total: usize,
    pub turns_truncated: bool,
    pub cache_truncated: bool,
    pub usage: CacheTokens,
    pub ping_usage: CacheTokens,
    pub raw_available_from_ms: Option<i64>,
}

/// Handles listed per turn of an opened conversation.
const MAX_TURN_REFS: usize = 100;

// Include all three event streams, including requests with no compression and
// retrievals without a join key. The latter remain in the unattributed bucket.
//
// One pass: the three streams are projected onto a common shape and grouped
// once by request id. The previous form emulated a full outer join — three
// grouped CTEs, a UNION of their keys, then three LEFT JOINs on `IS`, which
// SQLite served by materialising each CTE and building an automatic index on
// it. `GROUP BY` treats NULL request ids as one group exactly as `IS` matched
// them, and every per-stream MIN/MAX/SUM is taken over that stream's rows
// alone because the other streams contribute NULL or 0 to it.
const REQUESTS: &str = "
WITH u AS (
 SELECT request_id, time_ms o_time, NULL r_time, NULL p_time, model o_model, NULL p_model,
  NULL conversation, 1 compressions,
  CASE WHEN coalesce(outcome,'') <> 'discarded' THEN tokens_in-tokens_out ELSE 0 END gross,
  0 debit, 0 clients, 0 pings, 0 rounds, 0 errors, 0 latency_samples, 0 latency,
  NULL status, NULL error
 FROM optimization_events WHERE tenant=?1 AND time_ms>=?2 AND time_ms<?3
 UNION ALL
 SELECT request_id, NULL, time_ms, NULL, NULL, NULL, NULL, 0, 0,
  CASE WHEN found=1 AND withheld=0 THEN returned_tokens ELSE 0 END,
  0, 0, 0, 0, 0, 0, NULL, NULL
 FROM retrieval_events WHERE tenant=?1 AND time_ms>=?2 AND time_ms<?3
 UNION ALL
 SELECT request_id, NULL, NULL, time_ms, NULL, model, conversation, 0, 0, 0,
  CASE WHEN keep_warm=0 THEN 1 ELSE 0 END, keep_warm,
  CASE WHEN keep_warm=0 THEN retrieve_rounds ELSE 0 END,
  CASE WHEN keep_warm=0 AND (error IS NOT NULL OR status IS NULL OR status>=400) THEN 1 ELSE 0 END,
  CASE WHEN keep_warm=0 AND total_ms IS NOT NULL THEN 1 ELSE 0 END,
  CASE WHEN keep_warm=0 THEN coalesce(total_ms,0) ELSE 0 END,
  status, error
 FROM proxy_requests WHERE tenant=?1 AND time_ms>=?2 AND time_ms<?3
)
SELECT coalesce(MIN(p_time), MIN(o_time), MIN(r_time)), request_id,
 coalesce(MAX(p_model), MAX(o_model)), MAX(conversation),
 SUM(clients), SUM(pings), SUM(compressions), SUM(gross), SUM(debit),
 SUM(rounds), SUM(errors), SUM(latency_samples), SUM(latency), MAX(status), MAX(error)
FROM u GROUP BY request_id ORDER BY 1 DESC, request_id DESC";

/// One line of an opportunity table while its rows are still passing.
#[derive(Default)]
struct Tally {
    messages: i64,
    tokens: i64,
    /// Distinct requests, by their index in this read.
    requests: HashSet<usize>,
    example_request: Option<String>,
}

impl Tally {
    fn add(&mut self, messages: i64, tokens: i64, index: usize, request: &str) {
        self.messages += messages;
        self.tokens += tokens;
        if self.requests.insert(index)
            && self
                .example_request
                .as_deref()
                .is_none_or(|least| request < least)
        {
            self.example_request = Some(request.to_owned());
        }
    }
}

/// The tallies as listed: most tokens first, then by name.
fn ranked(tallies: BTreeMap<String, Tally>) -> Vec<Opportunity> {
    let mut out: Vec<Opportunity> = tallies
        .into_iter()
        .map(|(name, tally)| Opportunity {
            name,
            messages: tally.messages,
            tokens: tally.tokens,
            requests: tally.requests.len() as u64,
            example_request: tally.example_request,
        })
        .collect();
    out.sort_by_key(|item| std::cmp::Reverse(item.tokens));
    out
}

fn tally<'a>(tallies: &'a mut BTreeMap<String, Tally>, name: &str) -> &'a mut Tally {
    if !tallies.contains_key(name) {
        tallies.insert(name.to_owned(), Tally::default());
    }
    tallies.get_mut(name).expect("inserted above")
}

/// What `analysis` says about the window's compressions.
struct Opportunities {
    outcomes: Vec<Opportunity>,
    breakdowns: Vec<Opportunity>,
    skips: Vec<Opportunity>,
}

impl StatsReader {
    pub fn analysis(
        &self,
        tenant: &str,
        from: i64,
        to: i64,
        detail: Option<&str>,
    ) -> Result<AnalysisReport, StatsError> {
        // A read transaction keeps all panels on the same committed snapshot.
        let tx = self.conn.unchecked_transaction()?;
        let cache = self.cache(tenant, from, to, usize::MAX, detail)?;
        let mut groups = BTreeMap::<Option<String>, Efficiency>::new();
        let mut turns = Vec::new();
        let mut turns_total = 0;
        // The cache report's turns by request id: looked up once per detail
        // turn, which a linear search made quadratic in the turn count.
        let cache_turns: std::collections::HashMap<&str, _> = cache
            .turns
            .iter()
            .flatten()
            .map(|t| (t.request_id.as_str(), t))
            .collect();
        let mut stmt = self.conn.prepare_cached(REQUESTS)?;
        let mut rows = stmt.query((tenant, from, to))?;
        while let Some(row) = rows.next()? {
            let time: i64 = row.get(0)?;
            let request: Option<String> = row.get(1)?;
            let model: Option<String> = row.get(2)?;
            let conversation: Option<String> = row.get(3)?;
            let clients = row.get::<_, i64>(4)? as u64;
            let pings = row.get::<_, i64>(5)? as u64;
            let compressions = row.get::<_, i64>(6)? as u64;
            let gross: i64 = row.get(7)?;
            let debit: i64 = row.get(8)?;
            let rounds: i64 = row.get(9)?;
            let g = groups
                .entry(conversation.clone())
                .or_insert_with(|| Efficiency {
                    conversation: conversation.clone(),
                    first_ms: time,
                    last_ms: time,
                    ..Default::default()
                });
            g.first_ms = g.first_ms.min(time);
            g.last_ms = g.last_ms.max(time);
            if let Some(m) = &model
                && !g.models.contains(m)
            {
                g.models.push(m.clone());
                g.models.sort();
            }
            g.client_turns += clients;
            g.pings += pings;
            g.compressions += compressions;
            g.saved_gross += gross;
            g.retrieved_tokens += debit;
            g.saved_net += gross - debit;
            g.retrieval_rounds += rounds;
            g.errors += row.get::<_, i64>(10)? as u64;
            g.latency_samples += row.get::<_, i64>(11)? as u64;
            g.latency_ms_total += row.get::<_, f64>(12)?;
            if detail.is_some() && conversation.as_deref() == detail {
                turns_total += 1;
                if turns.len() < MAX_TURNS {
                    let request_id = request.unwrap_or_default();
                    let cache_turn = cache_turns.get(request_id.as_str()).map(|t| (*t).clone());
                    turns.push(AnalysisTurn {
                        time_ms: time,
                        request_id,
                        model,
                        keep_warm: pings > 0 && clients == 0,
                        status: row.get(13)?,
                        error: row.get(14)?,
                        compressions,
                        saved_gross: gross,
                        retrieved_tokens: debit,
                        saved_net: gross - debit,
                        retrieval_rounds: rounds,
                        total_ms: if row.get::<_, i64>(11)? as u64 > 0 {
                            Some(row.get(12)?)
                        } else {
                            None
                        },
                        cache: cache_turn,
                        references: Vec::new(),
                        references_truncated: false,
                    });
                }
            }
        }
        drop(rows);
        drop(stmt);
        self.turn_references((tenant, from, to), &mut turns)?;
        turns.reverse();
        let unattributed = groups.remove(&None).unwrap_or_default();
        for c in &cache.conversations {
            if let Some(g) = groups.get_mut(&Some(c.conversation.clone())) {
                g.cache = Some(c.clone());
            }
        }
        let mut conversations: Vec<_> = groups.into_values().collect();
        conversations.sort_by_key(|c| c.saved_net);
        let Opportunities {
            outcomes,
            breakdowns,
            skips,
        } = self.opportunities(tenant, from, to)?;
        let raw_available_from_ms = self.conn.query_row("SELECT MIN(t) FROM (SELECT MIN(time_ms) t FROM optimization_events WHERE tenant=?1 UNION ALL SELECT MIN(time_ms) FROM retrieval_events WHERE tenant=?1 UNION ALL SELECT MIN(time_ms) FROM proxy_requests WHERE tenant=?1)", [tenant], |r| r.get(0))?;
        let report = AnalysisReport {
            tenant: tenant.into(),
            from_ms: from,
            to_ms: to,
            conversations,
            unattributed,
            outcomes,
            skips,
            breakdowns,
            turns: detail.map(|_| turns),
            turns_total,
            turns_truncated: turns_total > MAX_TURNS,
            cache_truncated: cache.truncated,
            usage: cache.totals,
            ping_usage: cache.pings,
            raw_available_from_ms,
        };
        tx.commit()?;
        Ok(report)
    }

    /// Fill in the handles each displayed turn asked for.
    fn turn_references(
        &self,
        (tenant, from, to): (&str, i64, i64),
        turns: &mut [AnalysisTurn],
    ) -> Result<(), StatsError> {
        // Fetch only references for displayed turns, all of them in one query.
        // Never load fragment content.
        if !turns.is_empty() {
            let ids: Vec<&str> = turns.iter().map(|t| t.request_id.as_str()).collect();
            let ids = serde_json::to_string(&ids)?;
            let mut asked: HashMap<String, Vec<String>> = HashMap::new();
            let mut stmt = self.conn.prepare_cached(
                "SELECT DISTINCT request_id, ref FROM retrieval_events
                 WHERE tenant=?1 AND time_ms>=?2 AND time_ms<?3
                   AND request_id IN (SELECT value FROM json_each(?4))
                 ORDER BY request_id, ref",
            )?;
            let mut rows = stmt.query((tenant, from, to, &ids))?;
            while let Some(row) = rows.next()? {
                let refs = asked.entry(row.get(0)?).or_default();
                // One past the limit says there were more.
                if refs.len() <= MAX_TURN_REFS {
                    refs.push(row.get(1)?);
                }
            }
            for turn in turns {
                turn.references = asked.remove(&turn.request_id).unwrap_or_default();
                turn.references_truncated = turn.references.len() > MAX_TURN_REFS;
                turn.references.truncate(MAX_TURN_REFS);
            }
        }
        Ok(())
    }

    /// The outcomes, the model/mode/surface breakdowns and the skip reasons,
    /// from one read of the window's compressions.
    ///
    /// In SQL this was a materialised copy of the window grouped four times
    /// over and a second read unfolding the skip maps, with a sorted set of
    /// request ids behind every `COUNT(DISTINCT)`.
    fn opportunities(&self, tenant: &str, from: i64, to: i64) -> Result<Opportunities, StatsError> {
        let mut requests: HashMap<String, usize> = HashMap::new();
        let mut outcomes = BTreeMap::new();
        // Listed one after another, not ranked together.
        let mut dimensions: [(&str, BTreeMap<String, Tally>); 3] = [
            ("model", BTreeMap::new()),
            ("mode", BTreeMap::new()),
            ("surface", BTreeMap::new()),
        ];
        let mut skips = BTreeMap::new();
        let mut stmt = self.conn.prepare_cached(
            "SELECT request_id, messages_total, tokens_in, outcome, model, mode, surface,
                    skipped_by_reason, skipped_tokens_by_reason
             FROM optimization_events WHERE tenant=?1 AND time_ms>=?2 AND time_ms<?3",
        )?;
        let mut rows = stmt.query((tenant, from, to))?;
        while let Some(row) = rows.next()? {
            let request = text(row, 0)?.unwrap_or_default();
            let index = match requests.get(request) {
                Some(index) => *index,
                None => {
                    let index = requests.len();
                    requests.insert(request.to_owned(), index);
                    index
                }
            };
            let (messages, tokens): (i64, i64) = (row.get(1)?, row.get(2)?);
            let name = text(row, 3)?.unwrap_or("unrecorded");
            tally(&mut outcomes, name).add(messages, tokens, index, request);
            for (at, (_, names)) in dimensions.iter_mut().enumerate() {
                let name = text(row, 4 + at)?.unwrap_or("unrecorded");
                tally(names, name).add(messages, tokens, index, request);
            }
            let Some(reasons) = text(row, 7)? else {
                continue;
            };
            let reasons: BTreeMap<String, i64> = serde_json::from_str(reasons)?;
            let weights: BTreeMap<String, i64> = text(row, 8)?
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            for (reason, messages) in &reasons {
                let tokens = weights.get(reason).copied().unwrap_or(0);
                tally(&mut skips, reason).add(*messages, tokens, index, request);
            }
        }
        Ok(Opportunities {
            outcomes: ranked(outcomes),
            breakdowns: dimensions
                .into_iter()
                .flat_map(|(dimension, names)| {
                    ranked(names).into_iter().map(move |item| Opportunity {
                        name: format!("{dimension}: {}", item.name),
                        ..item
                    })
                })
                .collect(),
            skips: ranked(skips),
        })
    }
}

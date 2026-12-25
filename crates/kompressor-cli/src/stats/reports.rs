//! One function per report: read it, then print it as JSON or as a table.

use kompressor_stats::Bucket;
use kompressor_stats::breakdown::ConversationOrder;
use serde_json::json;

use crate::compress::print_json;
use crate::error::{CliError, CliResult};

use super::render::{print_cache, print_conversations, print_skips};
use super::source::Source;
use super::window::now_ms;

/// What every report is asked with.
#[derive(Clone, Copy)]
pub(super) struct Query<'a> {
    pub(super) source: &'a Source,
    pub(super) tenant: &'a str,
    pub(super) from: i64,
    pub(super) to: i64,
    pub(super) json: bool,
}

/// `stats summary`: requests, tokens, and savings gross and net.
pub(super) fn summary(query: Query<'_>) -> CliResult {
    let Query {
        source,
        tenant,
        from,
        to,
        json,
    } = query;
    let summary = source.summary(tenant, from, to)?;
    if json {
        print_json(&summary)?;
    } else {
        println!("tenant              {}", summary.tenant);
        println!("requests            {}", summary.requests);
        println!(
            "messages            {} total, {} compressed",
            summary.messages_total, summary.messages_compressed
        );
        println!(
            "tokens              {} in, {} out",
            summary.tokens_in, summary.tokens_out
        );
        println!("saved gross         {}", summary.saved_gross);
        println!(
            "retrieved back      {} over {} retrievals ({} hits, {:.1}% hit rate)",
            summary.retrieved_tokens,
            summary.retrievals,
            summary.retrieval_hits,
            summary.hit_rate * 100.0
        );
        println!("saved net           {}", summary.saved_net);
        for mode in &summary.by_mode {
            println!(
                "  mode {:<12} {} requests, {} gross",
                mode.mode, mode.requests, mode.saved_gross
            );
        }
        for surface in &summary.by_surface {
            println!(
                "  from {:<12} {} requests, {} gross",
                surface.surface, surface.requests, surface.saved_gross
            );
        }
    }
    Ok(())
}

/// `stats histogram`: savings over time.
pub(super) fn histogram(query: Query<'_>, bucket: Bucket) -> CliResult {
    let Query {
        source,
        tenant,
        from,
        to,
        json,
    } = query;
    let rows = source
        .histogram(tenant, from, to, bucket)
        .map_err(|e| CliError::runtime("reading the histogram", e))?;
    if json {
        print_json(&rows)?;
    } else {
        println!(
            "{:<22}  {:>8}  {:>12}  {:>12}  {:>12}",
            "bucket", "requests", "gross", "retrieved", "net"
        );
        for row in &rows {
            println!(
                "{:<22}  {:>8}  {:>12}  {:>12}  {:>12}",
                row.label, row.requests, row.saved_gross, row.retrieved_tokens, row.saved_net
            );
        }
    }
    Ok(())
}

/// `stats by-type`: messages per detected content type.
pub(super) fn by_type(query: Query<'_>) -> CliResult {
    let Query {
        source,
        tenant,
        from,
        to,
        json,
    } = query;
    let rows = source
        .by_type(tenant, from, to)
        .map_err(|e| CliError::runtime("reading type coverage", e))?;
    if json {
        print_json(&rows)?;
    } else {
        println!("{:<14}  {:>10}  {:>8}", "type", "messages", "share");
        for row in &rows {
            println!(
                "{:<14}  {:>10}  {:>7.2}%",
                row.content_type,
                row.messages,
                row.share * 100.0
            );
        }
    }
    Ok(())
}

/// `stats by-provider`: requests and savings per upstream mount.
pub(super) fn by_provider(query: Query<'_>) -> CliResult {
    let Query {
        source,
        tenant,
        from,
        to,
        json,
    } = query;
    let rows = source
        .only_local("by-provider")?
        .by_provider(tenant, from, to)
        .map_err(|e| CliError::runtime("reading provider coverage", e))?;
    if json {
        print_json(&rows)?;
    } else {
        println!(
            "{:<14}  {:>8}  {:>12}  {:>12}  {:>7}  sent to",
            "provider", "requests", "tokens in", "removed", "share"
        );
        for row in &rows {
            let name = if row.provider.is_empty() {
                "(unnamed)"
            } else {
                row.provider.as_str()
            };
            println!(
                "{:<14}  {:>8}  {:>12}  {:>12}  {:>6.2}%  {}",
                name,
                row.requests,
                row.tokens_in,
                row.saved,
                row.ratio * 100.0,
                row.hosts.join(", ")
            );
        }
    }
    Ok(())
}

/// `stats retrievals`: hits, misses and tokens put back.
pub(super) fn retrievals(query: Query<'_>) -> CliResult {
    let Query {
        source,
        tenant,
        from,
        to,
        json,
    } = query;
    let summary = source
        .retrievals(tenant, from, to)
        .map_err(|e| CliError::runtime("reading retrievals", e))?;
    if json {
        print_json(&summary)?;
    } else {
        println!("retrievals     {}", summary.retrievals);
        println!(
            "hits           {} ({:.1}%)",
            summary.hits,
            summary.hit_rate * 100.0
        );
        println!(
            "misses         {} of which {} expired",
            summary.misses, summary.expiries
        );
        println!(
            "ranged         {} ({:.1}%)",
            summary.ranged,
            summary.ranged_share * 100.0
        );
        println!("tokens back    {}", summary.retrieved_tokens);
        // Printed whenever it is non-zero, and never folded into the
        // rate above. A hit rate of 100% beside eleven withheld asks is
        // a true statement about the store and a misleading one about
        // the request, and the only cure is to say both.
        if summary.withheld > 0 {
            println!(
                "withheld       {} — the per-request token budget refused these \
                 before the store was read; raise proxy.retrieve_max_tokens_per_request",
                summary.withheld
            );
        }
        for reference in &summary.top_refs {
            print!(
                "  {} {} asks, {} hits, {} tokens",
                reference.reference,
                reference.retrievals,
                reference.hits,
                reference.returned_tokens
            );
            if reference.withheld > 0 {
                print!(", {} withheld", reference.withheld);
            }
            println!();
        }
    }
    Ok(())
}

/// `stats request`: one request's economy.
pub(super) fn request(query: Query<'_>, id: &str) -> CliResult {
    let Query {
        source,
        tenant,
        json,
        ..
    } = query;
    let economy = source
        .only_local("request")?
        .request(tenant, id)
        .map_err(|e| CliError::runtime("reading the request", e))?;
    match economy {
        Some(economy) => {
            if json {
                print_json(&economy)?;
            } else {
                println!("request        {}", economy.request_id);
                println!("tenant         {}", economy.tenant);
                println!(
                    "mode           {}",
                    economy.mode.as_deref().unwrap_or("(never compressed)")
                );
                println!("compressions   {}", economy.compressions);
                println!(
                    "tokens         {} in, {} out",
                    economy.tokens_in, economy.tokens_out
                );
                println!("saved gross    {}", economy.saved_gross);
                println!("saved net      {}", economy.saved_net);
                if let Some(proxy) = &economy.proxy {
                    println!(
                        "provider       {} prompt tokens billed, {} from cache",
                        proxy.prompt_tokens.unwrap_or(0),
                        proxy.cache_read_tokens.unwrap_or(0)
                    );
                }
            }
        }
        None => {
            if json {
                print_json(&json!({"request_id": id, "found": false}))?;
            }
            return Err(CliError::Runtime(format!(
                "no events recorded for request {id} under tenant '{tenant}'"
            )));
        }
    }
    Ok(())
}

/// `stats report`: the self-contained HTML page.
pub(super) fn html(query: Query<'_>, bucket: Bucket) -> CliResult {
    let Query {
        source,
        tenant,
        from,
        to,
        json,
    } = query;
    // `--format json` is meaningless for a page, and silently ignoring
    // a flag the caller passed is how they end up wondering why their
    // pipeline got HTML.
    if json {
        return Err(CliError::Usage(
            "stats report renders HTML; --format json is not available for it. The \
             other reports take --format json and carry the same numbers."
                .into(),
        ));
    }
    let data = crate::report::ReportData::gather(
        source.only_local("the HTML report")?,
        tenant,
        from,
        to,
        bucket,
        now_ms(),
    )
    .map_err(|e| CliError::runtime("building the report", e))?;
    print!("{}", crate::report::render(&data));
    Ok(())
}

/// `stats cache`: what the provider billed, by model.
pub(super) fn cache(query: Query<'_>) -> CliResult {
    let Query {
        source,
        tenant,
        from,
        to,
        json,
    } = query;
    let report = source
        .only_local("cache")?
        .cache_billing(tenant, from, to)
        .map_err(|e| CliError::runtime("reading cache usage", e))?;
    if json {
        print_json(&report)?;
    } else {
        print_cache(&report);
    }
    Ok(())
}

/// `stats skips`: why messages were left uncompressed.
pub(super) fn skips(query: Query<'_>) -> CliResult {
    let Query {
        source,
        tenant,
        from,
        to,
        json,
    } = query;
    let report = source
        .only_local("skips")?
        .skips(tenant, from, to)
        .map_err(|e| CliError::runtime("reading skip reasons", e))?;
    if json {
        print_json(&report)?;
    } else {
        print_skips(&report);
    }
    Ok(())
}

/// `stats conversations`: one row per conversation.
pub(super) fn conversations(query: Query<'_>, limit: usize, order: ConversationOrder) -> CliResult {
    let Query {
        source,
        tenant,
        from,
        to,
        json,
    } = query;
    let report = source
        .only_local("conversations")?
        .conversations(tenant, from, to, order, limit)
        .map_err(|e| CliError::runtime("reading conversations", e))?;
    if json {
        print_json(&report)?;
    } else {
        print_conversations(&report);
    }
    Ok(())
}

/// `stats store`: the most recent fragment-store sample.
pub(super) fn store(query: Query<'_>) -> CliResult {
    let Query {
        source,
        tenant,
        json,
        ..
    } = query;
    let sample = source
        .only_local("store")?
        .store(tenant)
        .map_err(|e| CliError::runtime("reading the store sample", e))?;
    match sample {
        Some(sample) => {
            if json {
                print_json(&json!({
                    "time_ms": sample.time_ms,
                    "live_refs": sample.live_refs,
                    "live_bytes": sample.live_bytes,
                }))?;
            } else {
                println!("sampled at     {}", sample.time_ms);
                println!("live refs      {}", sample.live_refs);
                println!("live bytes     {}", sample.live_bytes);
            }
        }
        None => {
            if json {
                print_json(&json!({"found": false}))?;
            } else {
                println!("no store sample has been recorded yet");
            }
        }
    }
    Ok(())
}

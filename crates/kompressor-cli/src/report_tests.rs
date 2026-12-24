use super::*;

#[test]
fn thousands_separators_and_negatives() {
    assert_eq!(num(0), "0");
    assert_eq!(num(999), "999");
    assert_eq!(num(1_000), "1,000");
    assert_eq!(num(1_234_567), "1,234,567");
    // Net is allowed to be negative, so the formatter has to be.
    assert_eq!(num(-42_000), "-42,000");
}

#[test]
fn timestamps_are_utc_civil_dates() {
    assert_eq!(stamp(0), "1970-01-01 00:00Z");
    assert_eq!(stamp(1_700_000_000_000), "2023-11-14 22:13Z");
    // A leap day, because the civil-from-days conversion is where that breaks.
    assert_eq!(stamp(1_709_164_800_000), "2024-02-29 00:00Z");
}

#[test]
fn markup_from_the_engine_is_escaped() {
    assert_eq!(escape("a<b>&\"c\""), "a&lt;b&gt;&amp;&quot;c&quot;");
}

#[test]
fn the_page_names_the_version_that_rendered_it() {
    let out = page(1_000, 0);
    let version = env!("CARGO_PKG_VERSION");
    assert!(
        out.contains(&format!("by kompressor {version}</p>")),
        "in the header line"
    );
    assert!(
        out.contains(&format!(
            "<meta name=\"generator\" content=\"kompressor {version}\">"
        )),
        "and in the document's metadata"
    );
}

#[test]
fn an_empty_window_renders_a_page_rather_than_a_panic() {
    // The case a cron job hits at 00:05 on a quiet morning.
    let rows: Vec<BucketRow> = Vec::new();
    let out = chart(&rows);
    assert!(out.contains("No compressions"));
    assert!(!out.contains("<svg"));
}

/// A page with one knob: the debit. Everything else is fixed so a failure
/// names the thing that moved.
fn page(saved_gross: i64, retrieved: i64) -> String {
    let summary = Summary {
        tenant: String::new(),
        from_ms: 0,
        to_ms: 86_400_000,
        requests: 3,
        messages_total: 30,
        messages_compressed: 12,
        tokens_in: 400_000,
        tokens_out: 400_000 - saved_gross,
        saved_gross,
        retrieved_tokens: retrieved,
        saved_net: saved_gross - retrieved,
        retrievals: 9,
        retrieval_hits: 7,
        hit_rate: 7.0 / 9.0,
        by_mode: Vec::new(),
        by_surface: Vec::new(),
    };
    let retrievals = RetrievalSummary {
        retrievals: 9,
        hits: 7,
        misses: 2,
        expiries: 1,
        ranged: 3,
        ranged_share: 3.0 / 9.0,
        hit_rate: 7.0 / 9.0,
        // The same figure the summary debits: both read it from
        // `retrieval_totals`, so the page must not show two numbers.
        retrieved_tokens: retrieved,
        withheld: 0,
        top_refs: Vec::new(),
    };
    render(&ReportData {
        summary,
        buckets: Vec::new(),
        types: Vec::new(),
        providers: Vec::new(),
        retrievals,
        bucket: Bucket::Day,
        generated_ms: 1_700_000_000_000,
    })
}

#[test]
fn the_page_shows_net_as_gross_minus_what_retrieval_put_back() {
    // The debit used to be read from the database and then dropped: the
    // page showed net and gross and no way to check one against the other.
    let out = page(100_000, 30_000);
    assert!(out.contains(">70,000<"), "net is the headline");
    assert!(out.contains(">100,000<"), "gross is still quotable");
    assert!(
        out.contains(">30,000<"),
        "the debit has to appear as a number, not only inside net"
    );
    assert!(
        out.contains("100,000 gross \u{2212} 30,000 retrieved"),
        "the arithmetic is spelled out where net is shown:\n{out}"
    );
    assert!(
        out.contains("tokens back"),
        "and again in the recoverability table"
    );
}

/// A page whose By mode table has something in it. `window_debit` is the
/// headline figure, which may exceed what the rows account for.
fn page_with_modes(rows: Vec<kompressor_stats::ModeTotals>, window_debit: i64) -> String {
    let saved_gross: i64 = rows.iter().map(|m| m.saved_gross).sum();
    let summary = Summary {
        tenant: String::new(),
        from_ms: 0,
        to_ms: 86_400_000,
        requests: 4,
        messages_total: 30,
        messages_compressed: 12,
        tokens_in: rows.iter().map(|m| m.tokens_in).sum(),
        tokens_out: rows.iter().map(|m| m.tokens_out).sum(),
        saved_gross,
        retrieved_tokens: window_debit,
        saved_net: saved_gross - window_debit,
        retrievals: 9,
        retrieval_hits: 7,
        hit_rate: 7.0 / 9.0,
        by_mode: rows,
        by_surface: Vec::new(),
    };
    let retrievals = RetrievalSummary {
        retrievals: 9,
        hits: 7,
        misses: 2,
        expiries: 1,
        ranged: 3,
        ranged_share: 3.0 / 9.0,
        hit_rate: 7.0 / 9.0,
        retrieved_tokens: window_debit,
        withheld: 0,
        top_refs: Vec::new(),
    };
    render(&ReportData {
        summary,
        buckets: Vec::new(),
        types: Vec::new(),
        providers: Vec::new(),
        retrievals,
        bucket: Bucket::Day,
        generated_ms: 1_700_000_000_000,
    })
}

fn mode_row(name: &str, gross: i64, retrieved: i64) -> kompressor_stats::ModeTotals {
    kompressor_stats::ModeTotals {
        mode: name.to_string(),
        requests: 2,
        tokens_in: gross * 2,
        tokens_out: gross,
        saved_gross: gross,
        retrieved_tokens: retrieved,
    }
}

#[test]
fn the_by_mode_table_shows_net_and_the_debit_per_mode() {
    let out = page_with_modes(
        vec![
            mode_row("aggressive", 1_500, 0),
            mode_row("recoverable", 8_000, 400),
        ],
        400,
    );
    assert!(out.contains("<th class=\"n\">net</th>"), "net column");
    assert!(
        out.contains("<th class=\"n\">retrieved</th>"),
        "retrieved column"
    );
    // recoverable: 8,000 gross - 400 = 7,600 net.
    assert!(out.contains(">7,600<"), "recoverable net:\n{out}");
    assert!(out.contains(">400<"), "recoverable debit");
    // A mode that mints no handles reads net == gross rather than blank.
    assert!(
        out.contains(">1,500<"),
        "aggressive gross and net both 1,500"
    );
    // Nothing is unattributed here, so no apology note.
    assert!(
        !out.contains("appear in no row above"),
        "a fully attributed window must not claim otherwise"
    );
}

#[test]
fn a_retrieval_belonging_to_no_mode_is_called_out_rather_than_dropped() {
    // 400 charged to recoverable, 437 in the window: the 37 were fetched on
    // a request nothing compressed. Silently showing 400 would make the
    // column look like it added up when it does not.
    let out = page_with_modes(vec![mode_row("recoverable", 8_000, 400)], 437);
    assert!(
        out.contains("appear in no row above"),
        "the shortfall has to be stated:\n{out}"
    );
    assert!(out.contains("37 of the 437 retrieved tokens"));
}

#[test]
fn the_headline_cards_read_in_the_order_the_arithmetic_does() {
    // tokens in -> net -> retrieved -> gross. The order is the point: it
    // reads as one sentence, ending on the flattering number rather than
    // opening with it. A reshuffle that looks harmless undoes that.
    let out = page(100_000, 30_000);
    let at = |label: &str| {
        out.find(&format!("<span class=\"label\">{label}</span>"))
            .unwrap_or_else(|| panic!("no card labelled {label}"))
    };
    let order = ["tokens in", "tokens net", "retrieved", "gross"];
    let positions: Vec<usize> = order.iter().map(|l| at(l)).collect();
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "cards are out of order: {order:?} landed at {positions:?}"
    );
    // "gross" must not match the "tokens net" footnote that mentions it.
    assert!(at("gross") > at("retrieved"));
    assert!(out.contains(">400,000<"), "tokens in is shown");
}

#[test]
fn a_window_retrieval_cost_more_than_it_saved_reports_a_negative_net() {
    // Not hypothetical: one request retrieving ~28 KB over ten rounds
    // re-injected roughly 67K tokens against about 7K saved. A page that
    // clamped this at zero would be hiding the one result worth seeing.
    let out = page(7_000, 67_000);
    assert!(out.contains(">-60,000<"), "net stays negative:\n{out}");
    assert!(out.contains("7,000 gross \u{2212} 67,000 retrieved"));
    // And the share-of-prompt headline goes with it rather than reading 0%.
    assert!(out.contains("-15.0%"), "net over tokens in is negative too");
}

#[test]
fn a_negative_bucket_is_drawn_below_the_axis() {
    let row = |net: i64| BucketRow {
        bucket_ms: 0,
        label: "2026-09-22".into(),
        requests: 1,
        tokens_in: 100,
        tokens_out: 50,
        saved_gross: 50,
        retrieved_tokens: (50 - net).max(0),
        saved_net: net,
    };
    let out = chart(&[row(100), row(-40)]);
    assert!(out.contains("class=\"pos\""));
    assert!(
        out.contains("class=\"neg\""),
        "a window the retrieve loop cost more than it saved has to be visible"
    );
}

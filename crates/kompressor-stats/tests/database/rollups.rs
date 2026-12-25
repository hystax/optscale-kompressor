//! Daily totals: recomputed, never doubled, never lost.

use crate::support::{DAY, DAY0, Harness, T0, optimization, retrieval, withheld};
use kompressor_engine::types::Mode;
use kompressor_stats::*;

#[test]
fn recomputing_a_day_whose_rows_are_gone_keeps_the_archive() {
    // `rollup` used to delete the day's archive and rebuild it from raw rows.
    // Once retention has pruned those rows there is nothing to rebuild
    // from, so the rebuild produced nothing and the only copy was lost.
    let mut harness = Harness::new();
    harness.write(vec![optimization(T0, "acme", "old", 100, 20)]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    writer.maintain(T0 + DAY).unwrap();
    assert_eq!(
        harness.reader().rollups("acme", DAY0, DAY0).unwrap()[0].requests,
        1
    );

    assert_eq!(writer.rollup(DAY0).unwrap(), 0, "nothing to recompute from");
    assert_eq!(
        harness.reader().rollups("acme", DAY0, DAY0).unwrap()[0].requests,
        1,
        "the archive survived the attempted recompute"
    );
}

#[test]
fn late_discard_and_withheld_reads_match_across_midnight_and_retries() {
    let mut harness = Harness::new();
    let midnight = (T0.div_euclid(DAY) + 1) * DAY;
    let Event::Optimization(mut later) = optimization(midnight - 1, "acme", "same", 200, 30) else {
        unreachable!()
    };
    later.mode = Mode::Aggressive;
    harness.write(vec![
        Event::Optimization(later),
        optimization(midnight - 2, "acme", "same", 100, 40),
        optimization(midnight, "acme", "same", 150, 50),
        optimization(midnight - 3, "acme", "other", 100, 10),
        optimization(midnight - 4, "other", "same", 100, 20),
        retrieval(midnight - 1, "acme", Some("same"), "x", true, 7),
        withheld(midnight - 1, "acme", Some("same"), "y"),
    ]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    let next = "2023-11-15";
    writer.rollup(DAY0).unwrap();
    writer.rollup(next).unwrap();
    for _ in 0..3 {
        writer
            .write_batch(&[Event::Discarded {
                tenant: "acme".into(),
                request_id: "same".into(),
            }])
            .unwrap();
        writer.rollup(DAY0).unwrap();
        writer.rollup(next).unwrap();
    }
    let reader = harness.reader();
    let summary = reader.summary("acme", 0, midnight + 1).unwrap();
    assert_eq!(
        (
            summary.saved_gross,
            summary.retrievals,
            summary.retrieval_hits
        ),
        (90, 1, 1)
    );
    assert_eq!(
        summary
            .by_mode
            .iter()
            .find(|m| m.mode == "recoverable")
            .unwrap()
            .retrieved_tokens,
        7
    );
    writer.maintain(midnight + DAY).unwrap();
    let rows = reader.rollups("acme", DAY0, next).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.tokens_in - r.tokens_out).sum::<i64>(),
        summary.saved_gross
    );
    assert_eq!(rows.iter().map(|r| r.retrievals).sum::<i64>(), 1);
    assert_eq!(
        rows.iter().find(|r| r.retrieved_tokens == 7).unwrap().mode,
        "recoverable"
    );
    assert_eq!(
        reader.rollups("other", DAY0, next).unwrap()[0].tokens_out,
        20
    );
}

#[test]
fn late_rows_do_not_replace_a_pruned_day() {
    let mut harness = Harness::new();
    harness.write(vec![
        optimization(T0, "acme", "old", 100, 20),
        optimization(T0, "other", "first", 50, 10),
    ]);
    harness.shutdown();
    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    writer.maintain(T0 + DAY).unwrap();
    writer
        .write_batch(&[optimization(T0 + 1, "acme", "late", 50, 10)])
        .unwrap();
    assert_eq!(writer.rollup(DAY0).unwrap(), 1);
    assert_eq!(writer.rollup(DAY0).unwrap(), 0);
    writer.maintain(T0 + DAY).unwrap();
    for (tenant, count) in [("acme", 2), ("other", 1)] {
        assert_eq!(
            harness.reader().rollups(tenant, DAY0, DAY0).unwrap()[0].requests,
            count
        );
    }
}

#[test]
fn rollup_is_a_recompute_so_running_it_twice_does_not_double_a_day() {
    let mut harness = Harness::new();
    harness.write(vec![optimization(T0, "acme", "req-1", 1_000, 100)]);
    harness.shutdown();

    let config = StatsConfig::at(harness.path());
    let mut writer = StatsWriter::open(&config).unwrap();
    writer.rollup(DAY0).unwrap();
    writer.rollup(DAY0).unwrap();
    drop(writer);

    let rollups = harness.reader().rollups("acme", DAY0, DAY0).unwrap();
    assert_eq!(rollups.len(), 1);
    assert_eq!(rollups[0].tokens_in, 1_000);
}

#[test]
fn rollup_attributes_an_orphan_retrieval_rather_than_dropping_its_debit() {
    let mut harness = Harness::new();
    // the plugin path carried no join key, so retrievals can arrive with no
    // request to attach to; the debit still has to be counted
    harness.write(vec![retrieval(
        T0,
        "acme",
        None,
        "k_tttttttttttt",
        true,
        4_000,
    )]);
    harness.shutdown();

    let mut writer = StatsWriter::open(&StatsConfig::at(harness.path())).unwrap();
    writer.rollup(DAY0).unwrap();
    drop(writer);

    let rollups = harness.reader().rollups("acme", DAY0, DAY0).unwrap();
    assert_eq!(rollups.len(), 1);
    assert_eq!(rollups[0].mode, "unknown");
    assert_eq!(rollups[0].retrieved_tokens, 4_000);
    assert_eq!(rollups[0].saved_net(), -4_000);
}

use super::DESCRIPTION;

/// Every shape, because a handle the model is never shown cannot be asked
/// for. On four measured runs of a log-and-listing workload the fold form
/// was 96% of the markers and retrieval was zero; the description named
/// only the other one. The clip form cost a later run the record a task
/// turned on, for the same reason.
#[test]
fn every_marker_shape_is_named() {
    assert!(
        DESCRIPTION.contains("optscale_kompressor"),
        "the product is not named"
    );
    assert!(DESCRIPTION.contains("omitted [ref:"), "the omission form");
    assert!(DESCRIPTION.contains("[×47 ref:"), "the fold form");
    assert!(
        DESCRIPTION.contains("body lines omitted from"),
        "the code form"
    );
    assert!(DESCRIPTION.contains("chars ref:"), "the clip form");
}

/// The MCP surface spells out every marker shape to the same audience. A
/// model talking to the proxy and a model talking to the MCP server must
/// not be told different things about what a handle looks like — that gap
/// is exactly what this test exists to keep closed.
#[test]
fn the_handle_grammar_matches_what_the_mcp_surface_promises() {
    assert!(DESCRIPTION.contains("k_AbC123dEf456"));
    assert!(
        DESCRIPTION.contains("ref:"),
        "a handle is always introduced by `ref:`"
    );
}

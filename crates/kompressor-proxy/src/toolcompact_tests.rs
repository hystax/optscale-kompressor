use super::*;
use serde_json::json;

fn compacted(mut tool: Value) -> Value {
    compact_tool(&mut tool);
    tool
}

/// What a typed-model generator emits for a two-argument tool.
fn generated() -> Value {
    json!({
        "name": "read_file",
        "description": "Read a file.",
        "input_schema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.invalid/read_file.json",
            "title": "ReadFileArguments",
            "type": "object",
            "properties": {
                "file_path": {"title": "File Path", "type": "string",
                              "description": "The file to read.",
                              "markdownDescription": "The **file** to read."},
                "limit": {"title": "Limit", "type": "integer", "default": 2000,
                          "$comment": "kept in step with the reader"}
            },
            "required": ["file_path"],
            "additionalProperties": false
        }
    })
}

#[test]
fn generated_bookkeeping_goes_and_everything_a_model_reads_stays() {
    assert_eq!(
        compacted(generated()),
        json!({
            "name": "read_file",
            "description": "Read a file.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "file_path": {"type": "string", "description": "The file to read."},
                    "limit": {"type": "integer", "default": 2000}
                },
                "required": ["file_path"],
                "additionalProperties": false
            }
        })
    );
}

#[test]
fn it_is_idempotent_and_keeps_the_clients_key_order() {
    let once = compacted(generated());
    let mut twice = once.clone();
    assert!(!compact_tool(&mut twice), "nothing left to take");
    assert_eq!(twice, once);
    assert_eq!(
        serde_json::to_string(&once["input_schema"]).unwrap(),
        r#"{"type":"object","properties":{"file_path":{"type":"string","description":"The file to read."},"limit":{"type":"integer","default":2000}},"required":["file_path"],"additionalProperties":false}"#
    );
}

#[test]
fn a_title_that_says_something_is_kept() {
    let tool = json!({"name": "search", "input_schema": {
        "title": "Search the index",
        "type": "object",
        "properties": {
            "q": {"title": "Query string, in Lucene syntax", "type": "string"},
            "max_results": {"title": "maxResults", "type": "integer"}
        }
    }});
    let out = compacted(tool);
    assert_eq!(out["input_schema"]["title"], "Search the index");
    assert_eq!(
        out["input_schema"]["properties"]["q"]["title"],
        "Query string, in Lucene syntax"
    );
    assert!(
        out["input_schema"]["properties"]["max_results"]
            .get("title")
            .is_none(),
        "another spelling of the name is still only the name"
    );
    // Punctuation is not spelling: these say what their names do not.
    let punctuated = json!({"name": "build", "input_schema": {"type": "object", "properties": {
        "c": {"title": "C++", "type": "boolean"},
        "io": {"title": "I/O", "type": "string"}
    }}});
    assert_eq!(compacted(punctuated.clone()), punctuated);
}

#[test]
fn a_property_named_like_a_keyword_is_a_property() {
    let tool = json!({"name": "annotate", "input_schema": {
        "type": "object",
        "properties": {
            "title": {"type": "string", "description": "The note's title."},
            "$schema": {"type": "string"},
            "$comment": {"type": "string"},
            "markdownDescription": {"type": "string"}
        },
        "required": ["title"]
    }});
    assert_eq!(compacted(tool.clone()), tool);
}

#[test]
fn values_are_the_tools_data_and_are_not_looked_into() {
    let tool = json!({"name": "configure", "input_schema": {
        "type": "object",
        "properties": {
            "settings": {
                "type": "object",
                "default": {"$schema": "x", "$comment": "y", "title": "settings"},
                "examples": [{"$comment": "an example", "title": "t"}],
                "enum": [{"$comment": "one"}],
                "const": {"title": "settings", "$schema": "x"}
            }
        }
    }});
    assert_eq!(compacted(tool.clone()), tool);
}

#[test]
fn nested_schemas_are_reached_and_names_inside_them_are_respected() {
    let tool = json!({"type": "function", "function": {"name": "plan", "parameters": {
        "type": "object",
        "properties": {
            "steps": {"type": "array", "items": {
                "title": "Step",
                "type": "object",
                "$comment": "one step",
                "properties": {"label": {"title": "Label", "type": "string"}}
            }},
            "mode": {"anyOf": [
                {"type": "string", "$comment": "by name"},
                {"type": "integer"}
            ]}
        },
        "$defs": {"title": {"type": "string", "$comment": "a definition named title"}}
    }}});
    let out = compacted(tool);
    let parameters = &out["function"]["parameters"];
    let step = &parameters["properties"]["steps"]["items"];
    assert_eq!(
        step["title"], "Step",
        "not the name of the property it describes"
    );
    assert!(step.get("$comment").is_none());
    assert!(step["properties"]["label"].get("title").is_none());
    assert!(
        parameters["properties"]["mode"]["anyOf"][0]
            .get("$comment")
            .is_none()
    );
    assert_eq!(parameters["$defs"]["title"], json!({"type": "string"}));
}

#[test]
fn an_identifier_something_points_at_is_kept() {
    let mut tool = generated();
    tool["input_schema"]["properties"]["limit"] =
        json!({"$ref": "https://example.invalid/common.json#/limit"});
    let out = compacted(tool);
    assert!(
        out["input_schema"].get("$id").is_some(),
        "the reference resolves against it"
    );
    assert!(
        out["input_schema"].get("$schema").is_some(),
        "and how it resolves is the dialect's to say"
    );

    // A reference inside the document needs no identifier.
    let mut local = generated();
    local["input_schema"]["properties"]["limit"] = json!({"$ref": "#/$defs/limit"});
    let out = compacted(local);
    assert!(out["input_schema"].get("$id").is_none());
    assert!(out["input_schema"].get("$schema").is_none());

    // A dynamic or recursive reference resolves against it all the same.
    for keyword in ["$dynamicRef", "$recursiveRef"] {
        let mut dynamic = generated();
        dynamic["input_schema"]["properties"]["limit"] = json!({keyword: "tree.json#node"});
        assert!(
            compacted(dynamic)["input_schema"].get("$id").is_some(),
            "{keyword}"
        );
    }
}

/// `$schema` goes only where every dialect reads the schema alike. Each
/// of these means one thing under the dialect it names and another, or
/// nothing, under some other.
#[test]
fn a_dialect_the_schema_depends_on_stays_declared() {
    let draft7 = "http://json-schema.org/draft-07/schema#";
    let sensitive = [
        // A tuple until 2019-09; ignored by 2020-12, which wants
        // `prefixItems`.
        json!({"items": [{"type": "string"}, {"type": "integer"}], "additionalItems": false}),
        json!({"prefixItems": [{"type": "string"}]}),
        // Silenced by a sibling `$ref` until 2019-09, applied since.
        json!({"properties": {"n": {"$ref": "#/definitions/n", "maximum": 3}},
               "definitions": {"n": {"type": "integer"}}}),
        // A flag in draft-04, a bound in every later one.
        json!({"properties": {"n": {"type": "number", "exclusiveMinimum": 0}}}),
        json!({"dependencies": {"a": ["b"]}}),
        json!({"if": {"required": ["a"]}, "then": {"required": ["b"]}}),
        json!({"properties": {"kind": {"const": "x"}}}),
        json!({"properties": {"when": {"type": "string", "format": "date-time"}}}),
        json!({"unevaluatedProperties": false}),
        // A boolean schema, and a keyword this has never heard of.
        json!({"properties": {"anything": true}}),
        json!({"properties": {"n": {"type": "integer", "x-range": [1, 9]}}}),
        // A nested resource carries its own identity.
        json!({"properties": {"n": {"$id": "n.json", "type": "integer"}}}),
    ];
    for mut schema in sensitive {
        schema["$schema"] = json!(draft7);
        schema["type"] = json!("object");
        let tool = json!({"name": "t", "input_schema": schema});
        assert_eq!(compacted(tool.clone()), tool, "{tool}");
    }

    // Everything a plain typed model generates reads the same everywhere.
    let plain = json!({"name": "t", "input_schema": {
        "$schema": draft7, "type": "object",
        "properties": {
            "path": {"type": "string", "minLength": 1, "pattern": "^/"},
            "mode": {"enum": ["r", "w"], "default": "r"},
            "lines": {"type": "array", "items": {"$ref": "#/definitions/line"},
                      "maxItems": 9, "uniqueItems": true},
            "either": {"anyOf": [{"type": "null"}, {"type": ["integer", "string"]}]}
        },
        "definitions": {"line": {"type": "integer", "minimum": 1, "description": "1-based"}},
        "required": ["path"], "additionalProperties": false
    }});
    assert!(compacted(plain)["input_schema"].get("$schema").is_none());
}

/// A Markdown rendering goes only when the plain description already says
/// everything in it.
#[test]
fn a_markdown_description_that_says_more_is_kept() {
    let tool = |description: &str, markdown: &str| {
        json!({"name": "t", "input_schema": {"type": "object", "properties": {
            "path": {"type": "string", "description": description,
                     "markdownDescription": markdown}
        }}})
    };
    let kept = |tool: Value| {
        compacted(tool)["input_schema"]["properties"]["path"]
            .get("markdownDescription")
            .is_some()
    };
    assert!(!kept(tool("The file to read.", "The **file** to `read`.")));
    assert!(!kept(tool("Two\nlines.", "Two  lines.")));
    assert!(
        kept(tool(
            "The file to read.",
            "The file to read. **Must be absolute**; never pass a directory."
        )),
        "instructions the description does not carry"
    );
    assert!(kept(tool(
        "See the docs.",
        "See [the docs](https://example.invalid/d)."
    )));
    // With no description beside it, it is the description.
    let alone = json!({"name": "t", "input_schema": {"type": "object", "properties": {
        "path": {"type": "string", "markdownDescription": "The **file**."}
    }}});
    assert_eq!(compacted(alone.clone()), alone);
}

#[test]
fn every_family_keeps_its_schema_where_this_looks() {
    let schema = json!({"$schema": "x", "type": "object"});
    let responses = json!({"type": "function", "name": "shell", "parameters": schema});
    assert_eq!(
        compacted(responses)["parameters"],
        json!({"type": "object"})
    );
    // A hosted tool has no schema, and a definition that is not an object
    // is not a definition.
    let hosted = json!({"type": "web_search_20250305", "name": "web_search"});
    assert_eq!(compacted(hosted.clone()), hosted);
    assert_eq!(compacted(json!("tool")), json!("tool"));
}

#[test]
fn the_retrieve_tool_is_left_as_it_was_written() {
    let ours = json!({"name": RETRIEVE_TOOL_NAME, "input_schema": {"$schema": "x"}});
    let mut tools = vec![generated(), ours.clone(), compacted(generated())];
    assert_eq!(compact_tools(&mut tools), 1, "one had something to take");
    assert_eq!(tools[1], ours);
    assert_eq!(tools[0], tools[2]);
}

#[test]
fn a_policy_is_decided_once_and_a_conversation_under_way_is_left_alone() {
    let policies = ToolPolicies::default();
    assert!(policies.compacting(1, 1, true));
    // The setting is turned off; the conversation keeps what it has.
    assert!(policies.compacting(1, 5, false));
    // First seen five messages in: the provider holds its tools as written.
    assert!(!policies.compacting(2, 5, true));
    assert!(!policies.compacting(2, 7, true));
    // Off when it opened, and off it stays.
    assert!(!policies.compacting(3, 1, false));
    assert!(!policies.compacting(3, 3, true));
    assert_eq!(policies.tracked(), 3);
}

/// Every key `after` lacks that `before` had, by the key's own name.
fn removed_keys(before: &Value, after: &Value, into: &mut Vec<String>) {
    match (before, after) {
        (Value::Object(before), Value::Object(after)) => {
            for (key, item) in before {
                match after.get(key) {
                    Some(kept) => removed_keys(item, kept, into),
                    None => into.push(key.clone()),
                }
            }
        }
        (Value::Array(before), Value::Array(after)) => {
            assert_eq!(before.len(), after.len(), "no list changes length");
            for (item, kept) in before.iter().zip(after) {
                removed_keys(item, kept, into);
            }
        }
        _ => assert_eq!(before, after, "no value is rewritten"),
    }
}

/// Over every tool definition in the committed Claude Code capture: the
/// only difference compaction makes is the absence of keys it is allowed
/// to take, and nothing else moves, is reordered or is reworded.
#[test]
fn on_real_tool_definitions_only_the_listed_keys_are_taken() {
    use std::io::Read;
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/claude-capture.jsonl.gz"
    );
    let mut text = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).expect("the committed capture"))
        .read_to_string(&mut text)
        .expect("gzip");

    let mut seen = std::collections::BTreeSet::new();
    let (mut before_bytes, mut after_bytes, mut taken) = (0usize, 0usize, Vec::new());
    for line in text.lines() {
        let record: Value = serde_json::from_str(line).expect("a capture line");
        if record["dir"] != "client->proxy" {
            continue;
        }
        let Ok(body) = serde_json::from_str::<Value>(record["body"].as_str().unwrap_or("")) else {
            continue;
        };
        for tool in body["tools"].as_array().into_iter().flatten() {
            let written = serde_json::to_string(tool).unwrap();
            if !seen.insert(written.clone()) {
                continue;
            }
            let after = compacted(tool.clone());
            removed_keys(tool, &after, &mut taken);
            before_bytes += written.len();
            after_bytes += serde_json::to_string(&after).unwrap().len();
            // What is left is the original with those keys absent, in the
            // original order: the kept keys are a subsequence.
            let kept: Vec<&String> = after["input_schema"]
                .as_object()
                .map(|object| object.keys().collect())
                .unwrap_or_default();
            let original: Vec<&String> = tool["input_schema"]
                .as_object()
                .map(|object| object.keys().filter(|key| kept.contains(key)).collect())
                .unwrap_or_default();
            assert_eq!(kept, original, "key order is the client's");
        }
    }
    assert!(seen.len() >= 10, "the capture carries Claude Code's tools");
    assert!(!taken.is_empty(), "and they have something to take");
    for key in &taken {
        assert!(
            ["$schema", "$comment", "$id", "markdownDescription", "title"].contains(&key.as_str()),
            "{key} is not ours to remove"
        );
    }
    // The measurement the setting's documentation quotes.
    let saved = (before_bytes - after_bytes) as f64 / before_bytes as f64;
    eprintln!(
        "{} of {before_bytes} bytes, {:.2}%, from {} keys",
        before_bytes - after_bytes,
        saved * 100.0,
        taken.len()
    );
    assert!(
        (0.015..0.03).contains(&saved),
        "{saved:.4} of {before_bytes} bytes"
    );
}

/// At the cap the conversation idle longest goes, not the one decided
/// first: a long conversation still under way keeps its policy.
#[test]
fn a_conversation_still_in_use_is_not_the_one_evicted() {
    let policies = ToolPolicies::default();
    assert!(policies.compacting(0, 1, true));
    for conversation in 1..REMEMBER as u64 {
        policies.compacting(conversation, 1, true);
    }
    // The first one decided is used again, twenty messages in.
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert!(policies.compacting(0, 20, true));
    // The table is full; the next arrival evicts someone else.
    policies.compacting(u64::MAX, 1, true);
    assert!(
        policies.compacting(0, 21, true),
        "still compacted: an entry lost here would be re-decided as under way"
    );
}

#[test]
fn a_dry_run_measures_without_touching_and_is_remembered_per_definition() {
    let tools = vec![generated(), generated()];
    let before = tools.clone();
    let bytes = compactable_bytes(&tools);
    assert_eq!(tools, before);
    let mut compacted = tools.clone();
    compact_tools(&mut compacted);
    assert_eq!(
        bytes,
        serde_json::to_vec(&tools).unwrap().len() - serde_json::to_vec(&compacted).unwrap().len()
    );
    assert_eq!(compactable_bytes(&compacted), 0, "nothing left to take");

    let policies = ToolPolicies::default();
    assert_eq!(policies.measured(1, 77), None);
    policies.measure(1, 77, bytes);
    assert_eq!(policies.measured(1, 77), Some(bytes));
    assert_eq!(
        policies.measured(1, 78),
        None,
        "other definitions: measure again"
    );
    assert_eq!(policies.measured(2, 77), None);
}

#[test]
fn the_table_stays_bounded() {
    let policies = ToolPolicies::default();
    for conversation in 0..(REMEMBER as u64 + 16) {
        policies.compacting(conversation, 1, true);
    }
    assert_eq!(policies.tracked(), REMEMBER);
}

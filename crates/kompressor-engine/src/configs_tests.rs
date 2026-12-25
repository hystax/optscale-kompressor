use super::*;
use crate::types::Mode;

const YAML: &str = "\
# deployment settings
name: service
replicas: 3

# the ports the sidecar listens on
port: 8080
timeout: 30

# retries are cheap here
retries: 5
";

const TOML: &str = "\
[package]
# the crate name
name = \"thing\"
version = \"0.1.0\"

# dependencies follow
[dependencies]
serde = \"1\"

regex = \"1\"
";

const INI: &str = "\
; server configuration
[server]
; listening address
host = 127.0.0.1
port = 8080

; timeouts are in seconds
read = 30
write = 30
";

fn crush(content: &str) -> Option<String> {
    let opts = EngineOptions::default();
    let mut refs = RefCollector::disabled();
    crush_config(content, &opts, &Context::default(), &mut refs)
}

#[test]
fn yaml_toml_and_ini_are_each_recognised() {
    assert_eq!(config_flavor(YAML), Some(ConfigFlavor::Yaml));
    assert_eq!(config_flavor(TOML), Some(ConfigFlavor::Toml));
    assert_eq!(config_flavor(INI), Some(ConfigFlavor::Ini));
}

#[test]
fn a_semicolon_comment_is_what_separates_ini_from_toml() {
    // identical structure, one character apart
    let toml = "[a]\n# c\nx = 1\ny = 2\nz = 3\n";
    let ini = "[a]\n; c\nx = 1\ny = 2\nz = 3\n";
    assert_eq!(config_flavor(toml), Some(ConfigFlavor::Toml));
    assert_eq!(config_flavor(ini), Some(ConfigFlavor::Ini));
}

#[test]
fn markdown_is_not_mistaken_for_config() {
    let markdown = "\
# Title

Some introduction that runs on for a sentence.

## Steps

- install the thing
- configure the thing
- run the thing

See the notes below for details.
";
    assert_eq!(config_flavor(markdown), None);
}

#[test]
fn prose_is_not_mistaken_for_config() {
    let prose = "\
The service reads its configuration at startup.
Note: the file must exist before the process starts.
Otherwise it exits with a nonzero status.
Operators usually keep it under /etc.
There is no reload signal; restart instead.
";
    assert_eq!(config_flavor(prose), None);
}

#[test]
fn a_wall_of_urls_is_not_a_yaml_mapping() {
    // `http:` would be a key if the colon did not have to be followed by
    // whitespace, and a link dump would read as config
    let urls = "\
https://example.com/one
https://example.com/two
https://example.com/three
https://example.com/four
https://example.com/five
";
    assert_eq!(config_flavor(urls), None);
}

#[test]
fn a_body_too_short_to_judge_is_not_classified() {
    assert_eq!(config_flavor("a: 1\nb: 2\nc: 3\nd: 4\n"), None);
}

#[test]
fn a_bullet_list_alone_is_not_yaml() {
    let bullets = "- one\n- two\n- three\n- four\n- five\n";
    assert_eq!(config_flavor(bullets), None, "keys must dominate lists");
}

#[test]
fn comments_and_blanks_are_replaced_by_one_marker() {
    let out = crush(YAML).expect("a yaml body with three comments compresses");
    assert!(out.contains("name: service"));
    assert!(out.contains("retries: 5"));
    assert!(!out.contains("retries are cheap"));
    assert!(out.contains("comment/blank lines omitted"));
    assert!(chars_len(&out) < chars_len(YAML));
}

#[test]
fn the_elided_lines_are_counted_and_retained_in_order() {
    let opts = EngineOptions::default();
    let mut refs = RefCollector::new(65536);
    let out = crush_config(YAML, &opts, &Context::default(), &mut refs).unwrap();
    // three comments plus two blanks
    assert!(
        out.contains("[... 5 comment/blank lines omitted"),
        "got {out}"
    );
    assert!(out.contains("ref:k_"));
    let (_, fragment) = &refs.pairs()[0];
    assert!(fragment.starts_with("# deployment settings"));
    assert!(fragment.ends_with("# retries are cheap here"));
}

#[test]
fn the_marker_is_the_last_line() {
    let out = crush(TOML).unwrap();
    let last = out.lines().last().unwrap();
    assert!(last.starts_with("[... "), "got {last}");
}

#[test]
fn a_block_scalar_makes_the_whole_body_untouchable() {
    let yaml = format!("{YAML}script: |\n  # this is shell, not a remark\n  run --now\n");
    assert_eq!(config_flavor(&yaml), Some(ConfigFlavor::Yaml));
    assert_eq!(crush(&yaml), None, "a `#` inside a block scalar is content");
}

#[test]
fn every_block_scalar_indicator_spelling_is_caught() {
    for header in ["|", "|-", "|+", ">", ">-", "|2", "|2-", "|-2", ">+1"] {
        let yaml = format!("{YAML}script: {header}\n  # content\n  more\n");
        assert_eq!(crush(&yaml), None, "header {header} should block elision");
    }
}

#[test]
fn a_toml_multiline_string_makes_the_whole_body_untouchable() {
    for quote in ["'''", "\"\"\""] {
        let toml = format!("{TOML}notes = {quote}\n# not a comment\n{quote}\n");
        assert_eq!(crush(&toml), None, "quote {quote} should block elision");
    }
}

#[test]
fn an_ini_keeps_indented_comments_because_they_may_be_values() {
    let ini = "\
; server configuration
[server]
; listening address
host = 127.0.0.1
banner = first line
    # this is part of the banner
    ; so is this
port = 8080
; and this one is a real comment
read = 30
write = 30
";
    let out = crush(ini).expect("three column-zero comments are elidable");
    assert!(out.contains("    # this is part of the banner"));
    assert!(out.contains("    ; so is this"));
    assert!(!out.contains("; listening address"));
    assert!(
        out.contains("[... 3 comment/blank lines omitted"),
        "got {out}"
    );
}

#[test]
fn an_ini_keeps_blank_lines() {
    // a blank line can sit inside a multi-line value
    let out = crush(INI).expect("three column-zero comments are elidable");
    assert!(out.contains("\n\n"), "blanks survive in ini: {out:?}");
}

#[test]
fn the_lossless_gate_declines() {
    let opts = EngineOptions {
        mode: Mode::Lossless,
        ..Default::default()
    };
    let mut refs = RefCollector::disabled();
    assert_eq!(
        crush_config(YAML, &opts, &Context::default(), &mut refs),
        None,
        "elision is not reversible by construction"
    );
}

#[test]
fn too_few_elidable_lines_is_left_alone() {
    let yaml = "# one comment\nname: service\nport: 8080\ntimeout: 30\nretries: 5\n";
    assert_eq!(config_flavor(yaml), Some(ConfigFlavor::Yaml));
    assert_eq!(crush(yaml), None);
}

#[test]
fn a_body_that_is_not_config_is_left_alone() {
    assert_eq!(crush("just\nsome\nplain\nprose\nlines\nhere\n"), None);
}

#[test]
fn output_is_never_longer_than_the_input() {
    // three short comments cost less than the marker that would replace them
    let yaml = "#\n#\n#\nname: x\nport: 1\nhost: y\nuser: z\nmode: q\n";
    assert_eq!(config_flavor(yaml), Some(ConfigFlavor::Yaml));
    assert_eq!(crush(yaml), None, "a longer result must be refused");
}

#[test]
fn compression_is_deterministic() {
    let a = crush(YAML).unwrap();
    let b = crush(YAML).unwrap();
    assert_eq!(a, b);
}

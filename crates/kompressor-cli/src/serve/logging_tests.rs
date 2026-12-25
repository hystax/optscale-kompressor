use super::logging::init_logging;
use kompressor_core::config::LogConfig;

fn log(level: &str, format: &str) -> LogConfig {
    LogConfig {
        level: level.into(),
        format: format.into(),
        payloads: false,
    }
}

/// Installing a global subscriber twice is an error, and an error here would
/// take the process down at startup — the one moment nothing is logged yet
/// to say why.
#[test]
fn installing_the_subscriber_twice_is_survivable() {
    init_logging(&log("info", "json"));
    init_logging(&log("debug", "text"));
    init_logging(&log("not a level", "not a format"));
}

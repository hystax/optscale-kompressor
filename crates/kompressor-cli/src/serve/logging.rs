//! Where the log goes.

/// Install the log subscriber the `[log]` section describes.
///
/// Without this the whole binary is silent. `tracing` calls compile to nothing
/// at runtime unless a subscriber consumes them, so every `info!`, `warn!` and
/// `error!` in every crate — the upstream stream ending early, a compressor
/// panicking, a client hanging up — went nowhere, and `log.level` and
/// `log.format` configured a subscriber that was never built.
///
/// That is only visible when something goes wrong: a smoke run produced a
/// request that was compressed, forwarded, and abandoned mid-stream, and the
/// proxy's log file for the whole run was zero bytes.
///
/// `RUST_LOG` wins over the configured level, as the configuration says it does.
pub(super) fn init_logging(log: &kompressor_core::config::LogConfig) {
    init_logging_to(log, std::io::stdout, None);
}

/// [`init_logging`], writing somewhere other than stdout.
///
/// `ansi` is `Some(false)` for a destination that ends up in a file rather
/// than a terminal, where colour codes are noise in every line, and `None` to
/// leave the subscriber's own default alone. That default honours `NO_COLOR`;
/// `with_ansi(true)` overrides it, so stdout logging must not pass a value —
/// it did for one merge, and an operator's `NO_COLOR=1` stopped working.
pub(super) fn init_logging_to<W>(
    log: &kompressor_core::config::LogConfig,
    writer: W,
    ansi: Option<bool>,
) where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    use tracing_subscriber::filter::EnvFilter;
    use tracing_subscriber::fmt;

    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(&log.level))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    // `try_init` rather than `init`: a second call must not take the process
    // down, and a caller that already installed one keeps it.
    let _ = match (log.format.as_str(), ansi) {
        ("json", Some(ansi)) => fmt::Subscriber::builder()
            .json()
            .with_env_filter(filter)
            .with_writer(writer)
            .with_ansi(ansi)
            .try_init(),
        ("json", None) => fmt::Subscriber::builder()
            .json()
            .with_env_filter(filter)
            .with_writer(writer)
            .try_init(),
        (_, Some(ansi)) => fmt::Subscriber::builder()
            .with_env_filter(filter)
            .with_writer(writer)
            .with_ansi(ansi)
            .try_init(),
        (_, None) => fmt::Subscriber::builder()
            .with_env_filter(filter)
            .with_writer(writer)
            .try_init(),
    };
}

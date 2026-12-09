//! octos CLI entry point.

use clap::{CommandFactory, FromArgMatches};
use color_eyre::eyre::Result;

#[cfg_attr(not(feature = "api"), allow(unused_imports))]
use octos_cli::commands::{self, Args, Executable};

/// Write a panic report to any `io::Write` without panicking on BrokenPipe.
///
/// Extracted as a standalone function so unit tests can inject writers that
/// return `ErrorKind::BrokenPipe` or other I/O errors.
pub fn write_panic_report(w: &mut impl std::io::Write, msg: &str) {
    match w
        .write_all(msg.as_bytes())
        .and_then(|()| w.write_all(b"\n"))
    {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            // Observer left — nothing to report to, just continue.
        }
        Err(_) => {
            // Other I/O error — nothing more we can do.
        }
    }
}

/// Install the production error hooks: color-eyre EyreHook plus a panic
/// hook whose stderr write goes through [`write_panic_report`] (fallible,
/// BrokenPipe-swallowing). Shared by `main` and the `--test-panic` harness
/// entry so integration tests exercise the REAL production hook path.
pub fn install_error_hooks() -> color_eyre::Result<()> {
    let (panic_hook, eyre_hook) = color_eyre::config::HookBuilder::default().into_hooks();
    eyre_hook.install()?;
    std::panic::set_hook(Box::new(move |pi| {
        let report = panic_hook.panic_report(pi);
        let msg = format!("{report}");
        let mut err = std::io::stderr().lock();
        write_panic_report(&mut err, &msg);
    }));
    Ok(())
}

fn main() -> Result<()> {
    install_error_hooks()?;

    // Hidden chaos-test switch (outer-loop blueprint step ②): when
    // OCTOS_TEST_PANIC_AFTER_BOOT=1, panic immediately AFTER the production
    // hooks are installed. Integration tests use this to drive the REAL
    // production panic-hook path under a broken-pipe stderr and assert no
    // second panic / no SIGABRT. Never set in normal operation.
    if std::env::var("OCTOS_TEST_PANIC_AFTER_BOOT").as_deref() == Ok("1") {
        panic!("__test_panic__: intentional panic for production hook verification");
    }

    // Answer shell completion requests before argument parsing (#2413): with
    // `OCTOS_COMPLETE=<shell>` set the shell sources the registration script
    // and calls back into this binary on every tab; without it this is a
    // no-op. The var is namespaced — a generic `COMPLETE` exported for some
    // other tool must not brick every octos invocation. Must precede parsing —
    // mid-edit arguments don't parse cleanly.
    clap_complete::CompleteEnv::with_factory(<Args as clap::CommandFactory>::command)
        .var("OCTOS_COMPLETE")
        .complete();

    // `octos --minimal` (or `--bare`) is octos with nothing attached: the
    // kernel loop, a model and a shell tool. It branches off here, before
    // configuration, profiles, tracing or any subsystem is set up.
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some("--minimal" | "--bare")
    ) {
        return octos_drivers::minimal::run(std::env::args().skip(2));
    }

    // Parse into ArgMatches first (this preserves clap's --help/--version/error
    // handling exactly as `Args::parse()` did), materialize the typed Args, then
    // merge the layered `cli.<cmd>` startup defaults BEFORE any downstream reads
    // of the subcommand. Precedence: explicit CLI flag > env var > config.json
    // `cli.<cmd>` > built-in default (see `octos_cli::config_layer`).
    let matches = Args::command().get_matches();
    let mut args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    // Protected children must enter confinement before config, credentials,
    // tracing workers or a Tokio runtime can acquire ambient authority.
    if matches!(&args.command, commands::Command::HostPatch(_)) {
        return args.command.execute();
    }
    octos_cli::config_layer::apply(&mut args, &matches)?;

    // Determine log directory for serve command (enables rolling file logs)
    #[allow(unused_mut)]
    let mut log_dir: Option<std::path::PathBuf> = None;
    #[cfg(feature = "api")]
    if let commands::Command::Serve(ref cmd) = args.command {
        let data_dir = commands::resolve_data_dir(cmd.data_dir.clone())?;
        let dir = data_dir.join("logs");
        std::fs::create_dir_all(&dir).ok();
        log_dir = Some(dir);
    }

    // Initialize tracing (with optional rolling file output for serve). Some
    // commands emit a machine-readable stream on STDOUT (ACP/MCP JSON-RPC,
    // `profile` payloads, `chat --json`) and must keep it pure — one stray log
    // line corrupts it — so their console logs are routed to stderr. See
    // [`commands::reserve_stdout`] for the exact set.
    let reserve_stdout = commands::reserve_stdout(&args.command);
    let _log_guard = init_tracing(log_dir.as_deref(), reserve_stdout)?;

    args.command.execute()
}

/// Suppress verbose wire-payload traces from WS/HTTP transport crates (even under
/// `RUST_LOG=trace` or target-specific overrides) so raw JSON-RPC frames and auth
/// headers containing single-use invitation or bearer secrets never enter log sinks.
fn allow_tracing_target(meta: &tracing::Metadata<'_>) -> bool {
    if *meta.level() <= tracing::Level::INFO {
        return true;
    }
    let target = meta.target();
    ![
        "tungstenite",
        "tokio_tungstenite",
        "hyper",
        "hyper_util",
        "h2",
    ]
    .iter()
    .any(|prefix| target == *prefix || target.starts_with(&format!("{prefix}::")))
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
}

/// Scrub bearer, invitation, preview, and query-param token values before any log
/// byte reaches stdout, stderr, or daily rolling `logs/serve.*.log` files.
fn redact_log_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &input[i..];
        let lower_bearer = rest
            .as_bytes()
            .get(..7)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"bearer "));
        if lower_bearer {
            out.push_str(&rest[..7]);
            i += 7;
            let start = i;
            while i < bytes.len() && is_token_byte(bytes[i]) {
                i += 1;
            }
            if i > start {
                out.push_str("[REDACTED]");
            }
            continue;
        }
        let mut matched_prefix: Option<&str> = None;
        for prefix in [
            "octos.bearer.",
            "/api/team/preview/",
            "/api/team/download/",
            "\"token\":\"",
            "\"token\": \"",
            "\\\"token\\\":\\\"",
            "\\\"token\\\": \\\"",
            "?token=",
            "&token=",
            "?_token=",
            "&_token=",
        ] {
            if rest.starts_with(prefix) {
                matched_prefix = Some(prefix);
                break;
            }
        }
        if let Some(prefix) = matched_prefix {
            out.push_str(prefix);
            i += prefix.len();
            let start = i;
            while i < bytes.len() && is_token_byte(bytes[i]) {
                i += 1;
            }
            if i > start {
                out.push_str("[REDACTED]");
            }
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

struct RedactingWriter<W>(W);

impl<W: std::io::Write> std::io::Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let scrubbed = redact_log_secrets(&text);
        self.0.write_all(scrubbed.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

struct RedactingMakeWriter<M>(M);

impl<'a, M> tracing_subscriber::fmt::MakeWriter<'a> for RedactingMakeWriter<M>
where
    M: tracing_subscriber::fmt::MakeWriter<'a>,
{
    type Writer = RedactingWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter(self.0.make_writer())
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        RedactingWriter(self.0.make_writer_for(meta))
    }
}

/// Initialize tracing with console output and optional rolling file output.
///
/// When `log_dir` is `Some`, logs are also written to daily-rotated files
/// under that directory (e.g. `~/.octos/logs/serve.2026-03-09.log`), keeping
/// the last 7 days.  The returned guard must be held for the program lifetime.
fn init_tracing(
    log_dir: Option<&std::path::Path>,
    reserve_stdout: bool,
) -> Result<Option<tracing_appender::non_blocking::WorkerGuard>> {
    use std::io::IsTerminal as _;
    use tracing_subscriber::filter::filter_fn;
    use tracing_subscriber::fmt::writer::{BoxMakeWriter, MakeWriterExt};
    use tracing_subscriber::{EnvFilter, fmt, prelude::*};

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"))
        // Suppress noisy HTML5 parser warnings ("foster parenting not implemented")
        .add_directive("html5ever=error".parse().unwrap())
        .add_directive("tungstenite=warn".parse().unwrap())
        .add_directive("tokio_tungstenite=warn".parse().unwrap())
        .add_directive("hyper=warn".parse().unwrap())
        .add_directive("hyper_util=warn".parse().unwrap())
        .add_directive("h2=warn".parse().unwrap());

    // Check if JSON format is requested via environment
    let json_logs = std::env::var("OCTOS_LOG_JSON").is_ok();
    let (writer, guard) = if let Some(dir) = log_dir {
        // Rolling daily log file, keep last 7 days
        let file_appender = tracing_appender::rolling::RollingFileAppender::builder()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("serve")
            .filename_suffix("log")
            .max_log_files(7)
            .build(dir)
            .map_err(|e| eyre::eyre!("failed to create log file appender: {e}"))?;

        let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
        // A daemon's stderr can point at the same log. Mirror to stderr only for a terminal.
        let writer = if std::io::stderr().is_terminal() {
            BoxMakeWriter::new(std::io::stderr.and(non_blocking))
        } else {
            BoxMakeWriter::new(non_blocking)
        };

        (writer, Some(guard))
    } else if reserve_stdout {
        (BoxMakeWriter::new(std::io::stderr), None)
    } else {
        (BoxMakeWriter::new(std::io::stdout), None)
    };
    let writer = RedactingMakeWriter(writer);

    if json_logs {
        tracing_subscriber::registry()
            .with(
                fmt::layer()
                    .json()
                    .with_target(true)
                    .with_span_list(true)
                    .with_current_span(true)
                    .with_writer(writer)
                    .with_filter(filter_fn(allow_tracing_target)),
            )
            .with(filter)
            .init();
    } else {
        let layer = fmt::layer()
            .with_target(false)
            .compact()
            .with_writer(writer);
        let layer = if guard.is_some() {
            layer.with_ansi(false)
        } else {
            layer
        };
        tracing_subscriber::registry()
            .with(layer.with_filter(filter_fn(allow_tracing_target)))
            .with(filter)
            .init();
    }
    Ok(guard)
}

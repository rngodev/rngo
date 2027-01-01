use clap::{Parser, Subcommand};
use rngo::StopHandle;
use rngo_cli::{audit, eval, init, report, skills};
use std::io::Write;

/// Simulate code usage, record everything and analyze the results
#[derive(Parser)]
#[command(name = "rngo", version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize a directory for rngo
    ///
    /// Creates a `.rngo` directory, a starter `.rngo/spec.yml`, and
    /// updates `.gitignore`.
    Init {
        /// Directory to initialize
        #[arg(long, default_value = ".")]
        dir: std::path::PathBuf,
        /// Don't prompt for input and don't install agent skills
        ///
        /// Uses the current directory name as the project key and 1 as the
        /// seed.
        #[arg(long)]
        default: bool,
    },
    /// Evaluate a simulation
    ///
    /// Loads a spec, runs the simulation, routes events to channels,
    /// and records everything.
    Eval {
        /// Write  events to stdout (instead of routing to channels)
        #[arg(long)]
        stdout: bool,
        /// Check that the simulation can be built without generating or persisting anything
        #[arg(long)]
        dry_run: bool,
        /// Repeat an earlier eval's `now`, seed and scenarios: `last`, its ID, or the path of its directory or `log.sqlite`
        #[arg(long, value_name = "EVAL")]
        like: Option<std::path::PathBuf>,
        /// Cap the number of inputs an eval produces
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        limit: Option<u64>,
        /// Apply the changes the named scenario makes to the spec. Repeat to apply several in order: the last one wins
        #[arg(long = "scenario", value_name = "SCENARIO")]
        scenarios: Vec<String>,
        /// Use this time as `now` in the spec instead of when the eval starts, e.g. `2024-01-31T10:00:00Z`
        #[arg(long, value_name = "TIME", value_parser = eval::parse_now)]
        now: Option<jiff::Timestamp>,
        /// Use this seed instead of the spec's: a whole number, or `random` to pick a new one
        #[arg(long)]
        seed: Option<eval::Seed>,
        /// Wait for each event's timestamp before sending it instead of sending right away
        #[arg(long)]
        realtime: bool,
        /// A spec file, a `.rngo` directory, or a directory containing `.rngo` (default: `./.rngo`)
        path: Option<std::path::PathBuf>,
    },
    /// Work with the results of evals
    Audit {
        #[command(subcommand)]
        command: AuditCommands,
    },
    /// Manage rngo agent skills
    Skills {
        #[command(subcommand)]
        command: SkillsCommands,
    },
}

#[derive(Subcommand)]
enum AuditCommands {
    /// Print the results of an eval
    ///
    /// Reads the eval's log without changing it. Exits 0 if the results
    /// were printed, even if the eval failed.
    Export {
        /// How to write the results
        #[arg(long, value_enum, default_value_t)]
        format: audit::Format,
        /// The eval to export: its ID, or the path of its directory or `log.sqlite`
        #[arg(long, default_value = "last")]
        eval: std::path::PathBuf,
    },
}

#[derive(Subcommand)]
enum SkillsCommands {
    /// Download the latest rngo agent skills and install them
    ///
    /// Idempotent: any previously installed `rngo-` skills in the target
    /// directory are replaced with the latest release.
    Install {
        /// Where to install skills. Skips the interactive location prompt.
        #[arg(long)]
        path: Option<std::path::PathBuf>,
    },
}

/// Returns a handle stopped by the first Ctrl-C or SIGTERM; a second signal exits immediately.
fn stop_on_interrupt() -> StopHandle {
    let stop = StopHandle::new();
    let handler_stop = stop.clone();
    let installed = ctrlc::set_handler(move || {
        if handler_stop.is_stopped() {
            handler_stop.kill_processes();
            std::process::exit(130);
        }
        handler_stop.stop();
    });
    if let Err(e) = installed {
        eprintln!("warning: couldn't handle interrupts, stopping an eval won't audit it: {e}");
    }
    stop
}

fn main() {
    let cli = Cli::parse();

    match cli.command {
        Commands::Init { dir, default } => {
            if let Err(e) = init::init(&dir, default) {
                print_error(e.as_ref());
                std::process::exit(1);
            }
        }
        Commands::Eval {
            stdout,
            dry_run,
            like,
            limit,
            scenarios,
            now,
            seed,
            realtime,
            path,
        } => match eval::run(
            path.as_deref(),
            eval::EvalOptions {
                stdout,
                dry_run,
                like,
                limit,
                scenarios,
                now,
                seed,
                realtime,
                stop: stop_on_interrupt(),
            },
        ) {
            Ok(None) => {}
            Ok(Some(outcome)) => {
                if let Some(error) = outcome.unreported_error() {
                    eprintln!();
                    print_error(error);
                }
                outcome.print_summary();
                if outcome.status != eval::Status::Passed {
                    std::process::exit(1);
                }
            }
            Err(e) => {
                print_error(e.as_ref());
                std::process::exit(1);
            }
        },
        Commands::Audit { command } => match command {
            AuditCommands::Export { format, eval } => {
                let printed = audit::export(std::path::Path::new("."), &eval, format)
                    .and_then(|text| Ok(std::io::stdout().write_all(text.as_bytes())?));
                if let Err(e) = printed {
                    print_error(e.as_ref());
                    std::process::exit(1);
                }
            }
        },
        Commands::Skills { command } => match command {
            SkillsCommands::Install { path } => {
                if let Err(e) = skills::install(std::path::Path::new("."), path) {
                    print_error(e.as_ref());
                    std::process::exit(1);
                }
            }
        },
    }
}

/// Prints `error` to stderr, formatted by [`report::format_error`].
fn print_error(error: &(dyn std::error::Error + 'static)) {
    eprint!("{}", report::format_error(error));
}

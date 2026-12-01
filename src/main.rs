use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use leyline::{Repository, impact, mcp, server};

#[derive(Parser)]
#[command(version, about)]
struct Options {
    /// Git working tree to browse. Defaults to the current directory.
    #[arg(default_value = ".")]
    repository: PathBuf,

    /// Repository-relative Python import root. Repeat in priority order.
    #[arg(long, value_name = "PATH")]
    source_root: Vec<PathBuf>,

    /// Print a snapshot and exit.
    #[arg(long)]
    json: bool,

    /// Show the static impact of worktree changes as JSON and exit.
    #[arg(long, conflicts_with = "json")]
    impact: bool,

    /// Git commit to compare with the working tree. Defaults to HEAD.
    #[arg(long, requires = "impact", value_name = "REV")]
    base: Option<String>,

    /// Maximum dependency distance for --impact. Defaults to 3.
    #[arg(long, requires = "impact", value_name = "N", value_parser = impact_depth)]
    depth: Option<usize>,

    /// Start offset applied independently to each impact report section.
    #[arg(long, requires = "impact", value_name = "N")]
    offset: Option<usize>,

    /// Maximum entries per impact report section. Defaults to 200.
    #[arg(long, requires = "impact", value_name = "N")]
    limit: Option<usize>,

    /// Serve repository tools over MCP on stdin and stdout.
    #[arg(long, conflicts_with_all = ["json", "impact"])]
    mcp: bool,

    /// Local server port. Use 0 to pick a free port.
    #[arg(long, default_value_t = 0)]
    port: u16,

    /// Minimum seconds between scans.
    #[arg(long, default_value = "1", value_parser = scan_interval, value_name = "SECONDS")]
    interval: Duration,
}

fn scan_interval(value: &str) -> Result<Duration, String> {
    let message = "expected a finite positive number of seconds";
    let seconds: f64 = value.parse().map_err(|_| message.to_owned())?;
    if seconds <= 0.0 {
        return Err(message.to_owned());
    }
    Duration::try_from_secs_f64(seconds)
        .map(|duration| duration.max(Duration::from_nanos(1)))
        .map_err(|_| message.to_owned())
}

fn impact_depth(value: &str) -> Result<usize, String> {
    value
        .parse()
        .ok()
        .filter(|depth| (1..=impact::MAX_DEPTH).contains(depth))
        .ok_or_else(|| {
            format!(
                "expected a dependency depth from 1 to {}",
                impact::MAX_DEPTH
            )
        })
}

fn run(options: Options) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if options.mcp {
        return mcp::serve_directories(options.repository, options.source_root);
    }
    let mut repository = Repository::open(&options.repository, &options.source_root)?;
    if options.impact {
        let report = impact::analyze_page(
            &mut repository,
            options.base.as_deref().unwrap_or(impact::DEFAULT_BASE),
            options.depth.unwrap_or(impact::DEFAULT_DEPTH),
            options.offset.unwrap_or_default(),
            options.limit.unwrap_or(impact::DEFAULT_REPORT_LIMIT),
        )?;
        let mut stdout = io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, &report)?;
        writeln!(stdout)?;
    } else {
        if options.json {
            repository.scan()?;
            let mut stdout = io::stdout().lock();
            repository.write_json(&mut stdout)?;
            writeln!(stdout)?;
        } else {
            server::serve(repository, options.port, options.interval)?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Options::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("leyline: {error}");
            ExitCode::FAILURE
        }
    }
}

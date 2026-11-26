use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use leyline::{Repository, server};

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

fn run(options: Options) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut repository = Repository::open(&options.repository, &options.source_root)?;
    repository.scan()?;
    if options.json {
        let mut stdout = io::stdout().lock();
        repository.write_json(&mut stdout)?;
        writeln!(stdout)?;
    } else {
        server::serve(repository, options.port, options.interval)?;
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

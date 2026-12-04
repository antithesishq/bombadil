//! Runs the same test with each driver and browser through the `bombadil`
//! command, and reports how many states each one got through.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use serde::Deserialize;
use serde_json as json;
use url::Url;

/// Benchmark the BiDi driver against the browser driver
#[derive(Parser)]
struct Arguments {
    /// Application to test
    origin: Url,
    /// Specification FILE, or else the default one
    specification: Option<PathBuf>,
    /// How long each test runs, as `bombadil` takes it
    #[arg(long, default_value = "30s")]
    time_limit: String,
    /// The `bombadil` executable, or else the one next to this one
    #[arg(long)]
    bombadil: Option<PathBuf>,
    /// Run the BiDi tests without screenshots; the browser driver always
    /// takes them
    #[arg(long)]
    no_screenshots: bool,
}

const CONFIGURATIONS: &[(&str, &[&str])] = &[
    ("cdp chromium", &["browser", "test"]),
    ("bidi chromium", &["bidi", "test"]),
    ("bidi firefox", &["bidi", "test", "--browser", "firefox"]),
    (
        "cdp headless shell",
        &["browser", "test", "--chrome-variant", "headless-shell"],
    ),
    (
        "bidi headless shell",
        &["bidi", "test", "--chrome-variant", "headless-shell"],
    ),
];

#[derive(Deserialize)]
struct State {
    /// Missing from the record of a step that failed.
    metadata: Option<Metadata>,
}

#[derive(Deserialize)]
struct Metadata {
    /// Microseconds since the epoch.
    timestamp: u64,
}

const FAILURE_LOG_LINES: usize = 20;

/// When each state of a test was captured, in order.
fn run(
    bombadil: &Path,
    subcommand: &[&str],
    arguments: &Arguments,
    trace: &Path,
) -> Result<Vec<u64>> {
    let mut test = Command::new(bombadil);
    test.args(subcommand)
        .args(["--headless", "--no-sandbox", "--output-path-overwrite"])
        .args(
            (arguments.no_screenshots && subcommand[0] == "bidi")
                .then_some("--no-screenshots"),
        )
        .arg("--output-path")
        .arg(trace)
        .args(["--time-limit", &arguments.time_limit])
        .arg(arguments.origin.as_str())
        .args(&arguments.specification)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let test = test.output().context("failed to run bombadil")?;
    // A violation makes the test exit with 2, which is no failure here.
    if !matches!(test.status.code(), Some(0 | 2)) {
        let log = String::from_utf8_lossy(&test.stderr);
        let lines: Vec<&str> = log.lines().collect();
        let tail =
            lines[lines.len().saturating_sub(FAILURE_LOG_LINES)..].join("\n");
        bail!("the test failed: {}\n{tail}", test.status);
    }

    let states = Command::new(bombadil)
        .args(["trace", "--json"])
        .arg(trace)
        .output()
        .context("failed to read the trace")?;
    if !states.status.success() {
        bail!("could not read the trace: {}", states.status);
    }
    states
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| match json::from_slice::<State>(line) {
            Ok(state) => state.metadata.map(|metadata| Ok(metadata.timestamp)),
            Err(error) => Some(Err(error.into())),
        })
        .collect()
}

fn millis(duration: Duration) -> String {
    format!("{:.1}", duration.as_secs_f64() * 1000.0)
}

fn main() -> Result<()> {
    let arguments = Arguments::parse();
    let bombadil = match &arguments.bombadil {
        Some(bombadil) => bombadil.clone(),
        None => std::env::current_exe()?.with_file_name("bombadil"),
    };
    let directory = tempfile::tempdir()?;
    let trace = directory.path().join("trace");

    println!(
        "| driver | states | states/s | mean (millis) | p50 (millis) | \
         p95 (millis) |"
    );
    println!("|---|---:|---:|---:|---:|---:|");
    for (name, subcommand) in CONFIGURATIONS {
        let timestamps = match run(&bombadil, subcommand, &arguments, &trace) {
            Ok(timestamps) => timestamps,
            Err(error) => {
                eprintln!("{name}: {error:#}");
                continue;
            }
        };
        let mut steps: Vec<Duration> = timestamps
            .windows(2)
            .map(|pair| Duration::from_micros(pair[1].saturating_sub(pair[0])))
            .collect();
        if steps.is_empty() {
            eprintln!("{name}: fewer than two states");
            continue;
        }
        steps.sort_unstable();
        let total: Duration = steps.iter().sum();
        let percentile =
            |percent: usize| steps[(steps.len() - 1) * percent / 100];
        println!(
            "| {name} | {} | {:.1} | {} | {} | {} |",
            timestamps.len(),
            steps.len() as f64 / total.as_secs_f64(),
            millis(total / steps.len() as u32),
            millis(percentile(50)),
            millis(percentile(95)),
        );
    }
    Ok(())
}

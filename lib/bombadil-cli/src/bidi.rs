use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use antithesis_sdk::random::AntithesisRng;
use anyhow::{Context, Result, anyhow, bail};
use bombadil::driver::RunId;
use bombadil::specification::verifier::Specification;
use bombadil::styled;
use bombadil_bidi::launch::{self, BrowserKind, ConnectOptions, LaunchOptions};
use bombadil_bidi::options::BidiOptions;
use bombadil_bidi::strategy::{ExitReason, TestMode, TestResult, TestStrategy};
use bombadil_bidi::trace::FileTraceWriter;
use bombadil_browser::chromium::locate::{self, ChromeVariant};
use bombadil_browser::convert::ToInternal;
use bombadil_browser::cookie::BrowserCookie;
use bombadil_browser::header::HeaderValue;
use bombadil_browser::instrumentation::{
    self, BlockRegistry, InstrumentationConfig,
};
use bombadil_browser::match_pattern::MatchPattern;
use clap::Args;
use stdx::secret::{REDACTED, Secret};
use tempfile::TempDir;
use url::Url;

use crate::browser::Origin;
use crate::{browser_trace, duration, output_path};

const DEFAULT_WIDTH: u16 = 1024;
const DEFAULT_HEIGHT: u16 = 768;

const TEST_EXAMPLES: &str = "\
Examples:
  # Test a website in Firefox using the default specification
  bombadil bidi test --browser firefox --headless https://example.com

  # Test in Chromium, which needs chromedriver on the PATH
  bombadil bidi test --headless https://example.com my-spec.ts
";

const TEST_EXTERNAL_EXAMPLES: &str = "\
Examples:
  # Test in a Firefox started with `firefox --remote-debugging-port=9222`
  bombadil bidi test-external --remote ws://127.0.0.1:9222/session --create-target https://example.com

  # Test through a WebDriver server, e.g. `chromedriver --port=9515`
  bombadil bidi test-external --remote http://127.0.0.1:9515 --create-target https://example.com
";

#[derive(clap::Subcommand)]
pub enum Command {
    /// Run a test with a browser managed by Bombadil
    #[command(after_help = TEST_EXAMPLES)]
    Test {
        #[clap(flatten)]
        options: RunOptions,
        #[clap(flatten)]
        launch_options: ManagedBrowserOptions,
    },
    /// Run a test with an externally managed browser or WebDriver server
    #[command(after_help = TEST_EXTERNAL_EXAMPLES)]
    TestExternal {
        #[clap(flatten)]
        options: RunOptions,
        /// A WebDriver BiDi WebSocket (ws://) that takes new sessions, or a
        /// WebDriver server (http://)
        #[arg(long)]
        remote: Url,
        /// Whether Bombadil should open a new tab and navigate to the origin
        /// URL in it, as part of starting the test
        #[arg(long)]
        create_target: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Browser {
    Chromium,
    Firefox,
}

/// How to launch a browser managed by Bombadil.
#[derive(Args)]
pub struct ManagedBrowserOptions {
    /// Which browser to run. Chromium is found like `bombadil browser test`
    /// finds it, and driven through chromedriver, found by the CHROMEDRIVER
    /// environment variable or on the PATH. Firefox is found by the FIREFOX
    /// environment variable or on the PATH.
    #[arg(long, value_enum, default_value_t = Browser::Chromium)]
    browser: Browser,
    /// Whether the browser should run in a visible window or not
    #[arg(long, default_value_t = false)]
    headless: bool,
    /// Disable Chromium sandboxing
    #[arg(long, default_value_t = false)]
    no_sandbox: bool,
    /// Which kind of Chromium build to run. `headless-shell`
    /// (chrome-headless-shell) implies `--headless`. Firefox has one kind
    #[arg(long, value_enum, default_value_t = crate::browser::ChromeVariant::Full)]
    chrome_variant: crate::browser::ChromeVariant,
}

#[derive(Args)]
pub struct RunOptions {
    /// Starting URL of the test. Without `--allow-url`, exploration stays on
    /// the origin's scheme, host and port.
    pub origin: Origin,

    /// A custom specification in TypeScript or JavaScript, using the
    /// `@antithesishq/bombadil` package on NPM
    pub specification_file: Option<PathBuf>,

    /// Browser viewport width in pixels
    #[arg(long, default_value_t = DEFAULT_WIDTH)]
    pub width: u16,

    /// Browser viewport height in pixels
    #[arg(long, default_value_t = DEFAULT_HEIGHT)]
    pub height: u16,

    /// What types of JavaScript to instrument for coverage tracking.
    /// Comma-separated list of: "files", "inline". Instrumented scripts and
    /// documents are fetched by Bombadil rather than by the browser, and
    /// only when requested with GET.
    #[arg(long, default_value = "files,inline", value_parser = parse_instrumentation_config)]
    pub instrument_javascript: InstrumentationConfig,

    /// Write the table of instrumented coverage blocks that trace `branches`
    /// ids refer to (id, script, function, line) to this file, as JSON
    /// lines, as scripts are instrumented. The file must not exist, and its
    /// parent must. Without it no table is written.
    #[arg(long = "coverage-symbols", value_name = "FILE")]
    pub coverage_symbols_path: Option<PathBuf>,

    /// Comma-separated list of permissions to grant to the origin, by their
    /// Permissions API names, e.g. "geolocation"
    #[arg(long, default_value = "")]
    pub grant_permissions: String,

    /// Extra HTTP header to send with all browser requests, in KEY=VALUE
    /// format. Can be specified multiple times.
    // Not parsed by clap, as its errors echo the rejected value.
    #[arg(long = "header", value_name = "KEY=VALUE")]
    pub headers: Vec<Secret>,

    /// Cookie to set in the browser before testing. Accepts plain NAME=VALUE
    /// (scoped to the origin's host) or Set-Cookie syntax with the Domain,
    /// Path, Secure, and HttpOnly attributes. Can be specified multiple
    /// times.
    #[arg(long = "cookie", value_name = "SET-COOKIE")]
    pub cookies: Vec<Secret>,

    /// Exploration boundary as match patterns, e.g. `*://*.example.com/*`.
    /// Replaces the implicit origin match pattern.
    #[arg(long = "allow-url", value_name = "MATCH_PATTERN", value_parser = MatchPattern::parse)]
    pub allow_urls: Vec<MatchPattern>,

    /// Trace FILE to write (any filename), with embedded screenshots.
    /// Defaults to a unique file in system temp. Parents must exist.
    #[arg(long)]
    pub output_path: Option<PathBuf>,

    /// Overwrite any existing trace at `--output-path`
    #[arg(long)]
    pub output_path_overwrite: bool,

    /// Don't capture a screenshot of every state, which makes the test
    /// faster. The trace then has no images to inspect.
    #[arg(long)]
    pub no_screenshots: bool,

    /// Whether to exit the test when first failing property is found
    #[arg(long)]
    pub exit_on_violation: bool,

    /// Maximum time to run the test. Accepts a number with a unit suffix:
    /// s (seconds), m (minutes), h (hours), or d (days).
    #[arg(long, value_parser = duration::parse_duration)]
    pub time_limit: Option<Duration>,

    /// Reproduce a previous test run from a trace file, instead of random
    /// exploration
    #[arg(long, value_name = "TRACE_FILE", conflicts_with_all = ["time_limit", "exit_on_violation"])]
    pub reproduce: Option<PathBuf>,
}

pub fn run(command: Command) -> Result<()> {
    match command {
        Command::Test {
            options,
            launch_options,
        } => {
            let mut reproduce = vec!["bidi test".to_string()];
            let variant = ChromeVariant::from(launch_options.chrome_variant);
            let headless = launch_options.headless
                || variant == ChromeVariant::HeadlessShell;
            let (kind, executable) = match launch_options.browser {
                Browser::Chromium => {
                    if variant == ChromeVariant::HeadlessShell {
                        reproduce
                            .push("--chrome-variant headless-shell".into());
                    }
                    (BrowserKind::Chromium, locate::executable(variant)?)
                }
                Browser::Firefox => {
                    reproduce.push("--browser firefox".into());
                    (
                        BrowserKind::Firefox,
                        launch::locate("FIREFOX", "firefox")?,
                    )
                }
            };
            if headless {
                reproduce.push("--headless".into());
            }
            if launch_options.no_sandbox {
                reproduce.push("--no-sandbox".into());
            }
            let connect_options = ConnectOptions::Managed(LaunchOptions {
                kind,
                executable,
                chromedriver: match kind {
                    BrowserKind::Chromium => {
                        launch::locate("CHROMEDRIVER", "chromedriver")?
                    }
                    BrowserKind::Firefox => PathBuf::new(),
                },
                headless,
                no_sandbox: launch_options.no_sandbox,
                width: options.width,
                height: options.height,
            });
            test(options, connect_options, true, reproduce)
        }
        Command::TestExternal {
            options,
            remote,
            create_target,
        } => {
            let mut reproduce = vec![
                "bidi test-external".to_string(),
                format!("--remote {remote}"),
            ];
            if create_target {
                reproduce.push("--create-target".into());
            }
            test(
                options,
                ConnectOptions::External(remote),
                create_target,
                reproduce,
            )
        }
    }
}

fn parse_headers(raw: &[Secret]) -> Result<Vec<(String, HeaderValue)>> {
    let mut headers = Vec::with_capacity(raw.len());
    for (index, raw) in raw.iter().enumerate() {
        let Some((name, value)) = raw.expose().split_once('=') else {
            bail!("invalid --header #{}, expected KEY=VALUE", index + 1);
        };
        if name.is_empty() {
            bail!("invalid --header #{}, the name is empty", index + 1);
        }
        headers.push((name.to_string(), HeaderValue::new(name, value.into())));
    }
    Ok(headers)
}

fn parse_cookies(raw: &[Secret]) -> Result<Vec<BrowserCookie>> {
    raw.iter()
        .enumerate()
        .map(|(index, raw)| {
            BrowserCookie::parse(raw.expose()).map_err(|error| {
                anyhow!("invalid --cookie #{}: {error}", index + 1)
            })
        })
        .collect()
}

fn parse_instrumentation_config(
    raw: &str,
) -> std::result::Result<InstrumentationConfig, String> {
    let mut config = InstrumentationConfig::none();
    for part in raw.split(',').map(str::trim) {
        match part {
            "files" => config.instrument_files = true,
            "inline" => config.instrument_inline = true,
            "" => {}
            unknown => {
                return Err(format!(
                    "unknown instrumentation target '{unknown}', valid \
                     options are: files, inline"
                ));
            }
        }
    }
    Ok(config)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn test(
    options: RunOptions,
    connect_options: ConnectOptions,
    create_target: bool,
    mut reproduce: Vec<String>,
) -> Result<()> {
    let origin = options.origin.url;
    let extra_headers = parse_headers(&options.headers)?;
    let cookies = parse_cookies(&options.cookies)?;
    let redacted = !cookies.is_empty()
        || extra_headers.iter().any(|(_, value)| value.is_secret());

    reproduce.push(shell_quote(origin.as_str()));
    let specification = match &options.specification_file {
        Some(path) => {
            reproduce.push(path.display().to_string());
            let path = if path.is_relative() && !path.starts_with(".") {
                PathBuf::from(".").join(path)
            } else {
                path.clone()
            };
            log::info!("loading specification from file: {}", path.display());
            Specification {
                module_specifier: path.display().to_string(),
            }
        }
        None => {
            log::info!("using default specification");
            Specification {
                module_specifier: "@antithesishq/bombadil/browser/defaults"
                    .to_string(),
            }
        }
    };
    if options.width != DEFAULT_WIDTH {
        reproduce.push(format!("--width {}", options.width));
    }
    if options.height != DEFAULT_HEIGHT {
        reproduce.push(format!("--height {}", options.height));
    }
    if !options.grant_permissions.is_empty() {
        reproduce.push(format!(
            "--grant-permissions {}",
            shell_quote(&options.grant_permissions)
        ));
    }
    for (name, value) in &extra_headers {
        reproduce.push(format!(
            "--header {}",
            shell_quote(&format!("{name}={value}"))
        ));
    }
    for cookie in &cookies {
        reproduce
            .push(format!("--cookie {}", shell_quote(&cookie.to_string())));
    }
    for allow_url in &options.allow_urls {
        reproduce.push(format!("--allow-url '{allow_url}'"));
    }

    let allow_urls = if options.allow_urls.is_empty() {
        vec![
            MatchPattern::from_origin(&origin)
                .map_err(|reason| anyhow!("invalid allow url: {reason}"))?,
        ]
    } else {
        options.allow_urls
    };
    let mode = match &options.reproduce {
        None => TestMode::RandomWalk,
        Some(path) => TestMode::Reproduce(
            browser_trace::load_actions(path)?
                .into_iter()
                .map(|recorded| recorded.map(|action| action.to_internal()))
                .collect(),
        ),
    };
    if let Some(time_limit) = options.time_limit {
        log::info!(
            "test time limit set to {}",
            duration::format_duration(time_limit)
        );
    }

    let downloads = TempDir::with_prefix("bombadil-downloads-")?;
    log::info!(
        "storing browser downloads in {}",
        downloads.path().display()
    );
    let bidi_options = BidiOptions {
        width: options.width,
        height: options.height,
        create_target,
        downloads_directory: downloads.path().to_path_buf(),
        grant_permissions: options
            .grant_permissions
            .split(',')
            .map(|permission| permission.trim().to_string())
            .filter(|permission| !permission.is_empty())
            .collect(),
        extra_headers,
        cookies,
        instrumentation: options.instrument_javascript,
        screenshots: !options.no_screenshots,
    };

    let output_path = output_path::resolve_output_path(&options.output_path)?;
    // Created before the run, so that a path that cannot be written fails
    // the command at its start.
    let (blocks, symbols_writer) = match &options.coverage_symbols_path {
        None => (BlockRegistry::default(), None),
        Some(path) => {
            if stdx::fs::same_file(path, &output_path)
                || stdx::fs::same_location(path, &output_path)
            {
                bail!(
                    "--coverage-symbols and --output-path name the same file: {}",
                    path.display()
                );
            }
            let file = File::create_new(path).with_context(|| {
                format!("creating coverage symbols file {}", path.display())
            })?;
            let (blocks, blocks_new) = BlockRegistry::with_channel();
            let writer = thread::Builder::new()
                .name("coverage-symbols".into())
                .spawn(move || {
                    instrumentation::write_blocks(blocks_new, file)
                })?;
            (blocks, Some(writer))
        }
    };
    let trace_writer = FileTraceWriter::initialize(
        output_path.clone(),
        options.output_path_overwrite,
    )?;

    let interrupted = Arc::new(AtomicBool::new(false));
    {
        let interrupted = interrupted.clone();
        ctrlc::set_handler(move || {
            interrupted.store(true, Ordering::SeqCst);
        })?;
    }
    let mut strategy = TestStrategy {
        rng: AntithesisRng,
        mode,
        exit_on_violation: options.exit_on_violation,
        test_start: None,
        deadline: options
            .time_limit
            .map(|time_limit| SystemTime::now() + time_limit),
        violations_count: 0,
        allow_urls,
        quiet: false,
    };
    let result = bombadil_bidi::runner::launch(
        RunId::default(),
        origin,
        specification,
        bidi_options,
        connect_options,
        blocks.clone(),
        trace_writer,
        interrupted,
        &mut strategy,
    );
    let written = match symbols_writer {
        None => Ok(()),
        Some(writer) => {
            blocks.close();
            writer
                .join()
                .expect("coverage symbols writer panicked")
                .context("writing coverage symbols")
        }
    };
    let TestResult {
        exit_reason,
        violations_count,
    } = output_path::or_logged(result, written)?;

    let findings = match violations_count {
        0 => "".into(),
        1 => ", finding 1 violation".into(),
        n => format!(", finding {n} violations"),
    };
    let heading = styled::maybe_bold(match exit_reason {
        ExitReason::ExitOnViolation => format!("Test finished{findings}!"),
        ExitReason::TimeLimit => {
            format!("Test finished after time limit{findings}!")
        }
        ExitReason::Stalled => {
            format!("Test stopped after the browser stalled{findings}!")
        }
        ExitReason::Interrupted => {
            format!("Test was interrupted by SIGINT{findings}!")
        }
        ExitReason::Reproduced => format!("Reproduction finished{findings}!"),
        ExitReason::AllDefinite => {
            format!("Test finished with all properties definite{findings}!")
        }
    });
    let heading = if violations_count > 0 {
        styled::maybe_red(heading)
    } else {
        heading
    };

    let output_display = output_path.display();
    let inspect_command = styled::maybe_italic(format!(
        "bombadil browser inspect {output_display}"
    ));
    println!(
        "\n{heading}\n\nInspect the test results using:\
         \n\n  {inspect_command}\n",
    );
    if options.reproduce.is_none() {
        let command = styled::maybe_italic(format!(
            "bombadil {} --reproduce {output_display}",
            reproduce.join(" "),
        ));
        println!("Reproduce this test using:\n\n  {command}\n");
        if redacted {
            println!("Replace {REDACTED} with real values.\n");
        }
    }

    downloads.close()?;
    if violations_count > 0 {
        std::process::exit(2);
    }
    if let ExitReason::Stalled = exit_reason {
        std::process::exit(1);
    }
    Ok(())
}

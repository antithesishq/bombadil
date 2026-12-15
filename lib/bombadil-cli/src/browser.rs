use crate::interrupt::Interrupt;
use ::url::Url;
use antithesis_sdk::random::AntithesisRng;
use anyhow::{Context, Result, anyhow, bail};
use bombadil_browser::{
    browser_options::{BrowserOptions, Emulation, VirtualTimePolicy},
    chromium::{self, LaunchOptions},
    convert::ToInternal,
    cookie::{BrowserCookie, CookieName},
    driver::{BrowserDriver, DebuggerOptions},
    header::HeaderValue,
    match_pattern::MatchPattern,
    trace::writer::{FileOutputWriter, FileTraceWriter},
};
use clap::Args;
use std::{
    fs::File,
    io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};
use stdx::secret::{REDACTED, Secret};
use tempfile::TempDir;

use bombadil::{
    antithesis,
    driver::InterfaceDriver,
    fuzzer,
    model::{TemplateRegistry, Weights},
    replay::{Recorded, Replay},
    specification::{
        bundler::bundle,
        verifier::{Specification, Verifier},
    },
    styled,
};
use bombadil_browser::strategy::{
    ExitReason, TestMode, TestResult, TestStrategy,
};
use bombadil_browser::{
    browser::actions::{BrowserAction, BrowserActionTemplate},
    instrumentation::{
        self, BlockRegistry, CoverageComponents, InstrumentationConfig,
    },
};

use crate::action_templates::{ActionTemplates, ActionTemplatesOptions};
use crate::quest::{self, QuestOptions};
use crate::shrink::{self, ShrinkOptions};
use crate::{
    browser_trace, duration, fuzz_report, inspect_server, output_path,
};

const DEFAULT_WIDTH: u16 = 1024;
const DEFAULT_HEIGHT: u16 = 768;
const DEFAULT_DEVICE_SCALE_FACTOR: f64 = 1.0;

const TEST_EXAMPLES: &str = "\
Examples:
  # Test a website using the default specification
  bombadil browser test https://example.com

  # Use a custom specification and stop at the first violation
  bombadil browser test --exit-on-violation https://example.com spec.ts

  # Run headless for five minutes
  bombadil browser test --headless --time-limit 5m https://example.com

  # Grant specific Chrome permissions
  bombadil browser test --chrome-grant-permissions geolocation,notifications https://example.com

  # Speed up a timer-heavy app by automatically advancing virtual time in Chrome
  bombadil browser test --chrome-virtual-time-policy Advance https://example.com

  # Reproduce a test run (best-effort, fails on divergence)
  bombadil browser test --reproduce my-test https://example.com
";

const TEST_EXTERNAL_EXAMPLES: &str = "\
Examples:
  # Start Chromium (or an Electron app) with remote debugging enabled, and launch a test against the existing open target
  chromium --remote-debugging-port=9222 https://example.com
  bombadil browser test-external --remote-debugger http://localhost:9222 https://example.com
";

const SHRINK_EXAMPLES: &str = "\
Examples:
  # Shrink the trace in `my-test`, which violates a single property
  bombadil browser shrink --headless --trace my-test https://example.com

  # Shrink for a specific property, using four parallel browsers
  bombadil browser shrink --headless --trace my-test --property noErrors --parallelism 4 https://example.com spec.ts
";

const INSPECT_EXAMPLES: &str = "\
Examples:
  # Inspect the trace file named `my-test`
  bombadil browser inspect my-test

  # Serve on another port, without trying to open a browser
  bombadil browser inspect --port 8080 --no-open my-test
";

#[derive(clap::Subcommand)]
pub enum BrowserCommand {
    /// Run a test with a browser managed by Bombadil
    #[command(after_help = TEST_EXAMPLES)]
    #[command(group(clap::ArgGroup::new("replay_or_upload").args(["reproduce", "quest_upload"])))]
    Test {
        #[clap(flatten)]
        shared: RunSharedOptions,
        #[clap(flatten)]
        test_options: TestOptions,
        #[clap(flatten)]
        launch_options: ManagedBrowserOptions,
    },
    /// Run a test with an externally managed browser or Electron app (e.g. `chromium
    /// --remote-debugging-port=9992`)
    #[command(after_help = TEST_EXTERNAL_EXAMPLES)]
    #[command(group(clap::ArgGroup::new("replay_or_upload").args(["reproduce", "quest_upload"])))]
    TestExternal {
        #[clap(flatten)]
        shared: RunSharedOptions,
        #[clap(flatten)]
        test_options: TestOptions,
        /// Address to the remote debugger's server, e.g. http://localhost:9222
        #[arg(long)]
        remote_debugger: Url,
        /// Whether Bombadil should create a new tab and navigate to the origin URL in it, as part
        /// of starting the test (this should probably be false if you test an Electron app)
        #[arg(long)]
        create_target: bool,
    },
    /// Fuzz (running many tests) with a browser managed by Bombadil (preferred
    /// over `test`)
    Fuzz {
        #[clap(flatten)]
        run_shared_options: RunSharedOptions,
        #[clap(flatten)]
        fuzz_options: FuzzOptions,
        #[clap(flatten)]
        launch_options: ManagedBrowserOptions,
    },
    /// (EXPERIMENTAL) Shrink a trace with a property violation into a smaller
    /// one that still violates it (best-effort)
    #[command(after_help = SHRINK_EXAMPLES)]
    Shrink {
        #[clap(flatten)]
        target: ChromeTargetOptions,
        #[clap(flatten)]
        shrink_options: ShrinkOptions,
        #[clap(flatten)]
        launch_options: ManagedBrowserOptions,
    },
    /// Launch Bombadil Inspect to inspect a trace file
    #[command(after_help = INSPECT_EXAMPLES)]
    Inspect {
        /// Trace FILE to inspect (any filename, not a directory)
        trace_path: PathBuf,
        /// Port to bind the inspect server to
        #[arg(long, default_value_t = 1073)]
        port: u16,
        /// Skip auto-opening browser
        #[arg(long, default_value_t = false)]
        no_open: bool,
    },
}

#[derive(Args)]
pub struct RunOptions {
    /// Trace FILE to write (any filename).
    /// For fuzz, a file base: run.bin writes run-0.bin, run-1.bin, etc.
    /// Defaults to a unique file/base in system temp. Parents must exist.
    #[arg(long)]
    pub output_path: Option<PathBuf>,

    /// Overwrite any existing trace at `--output-path`. Without this flag,
    /// Bombadil refuses to replace an existing file.
    #[arg(long)]
    pub output_path_overwrite: bool,

    /// Write the table of instrumented coverage blocks that trace `branches`
    /// ids refer to (id, script, function, line, column, original source)
    /// to this file, as JSON lines, as scripts are instrumented. The file
    /// must not exist, and its parent must. Without it no table is written.
    #[arg(long = "coverage-symbols", value_name = "FILE")]
    pub coverage_symbols_path: Option<PathBuf>,

    /// Whether to exit the test when first failing property is found (useful in development and CI)
    #[arg(long)]
    pub exit_on_violation: bool,
}

#[derive(Args)]
pub struct RunSharedOptions {
    #[clap(flatten)]
    pub target: ChromeTargetOptions,
    #[clap(flatten)]
    pub output: RunOptions,

    #[clap(flatten)]
    pub action_templates: ActionTemplatesOptions,

    /// Give each state a `coverage.<script>#<function>` hash for every
    /// function whose blocks ran in that step: coverage as named hashes of
    /// the state. PREFIXES are script ID prefixes to include, comma separated
    /// (`--coverage-components=/app.js,/assets/chunks/theme`); without them
    /// every script is included. Vendor code never is. A script ID is the
    /// path and query of the script's URL, behind its host when the script
    /// is of another origin than the one under test
    /// (`cdn.example.com/lib/`).
    #[arg(
        long,
        value_name = "PREFIXES",
        num_args = 0..,
        require_equals = true,
        value_delimiter = ',',
        value_parser = clap::builder::NonEmptyStringValueParser::new(),
    )]
    pub coverage_components: Option<Vec<String>>,

    #[clap(flatten)]
    pub quest: QuestOptions,
}

#[derive(Args)]
pub struct TestOptions {
    /// Maximum time to run the test. Accepts a number with a unit suffix:
    /// s (seconds), m (minutes), h (hours), or d (days).
    #[arg(long, value_parser = duration::parse_duration)]
    pub time_limit: Option<Duration>,

    /// Reproduce a previous test run from a trace file, instead of random exploration.
    /// Mutually exclusive with `--time-limit` and `--exit-on-violation`.
    #[arg(long, value_name = "TRACE_FILE", conflicts_with_all = ["time_limit", "exit_on_violation"])]
    pub reproduce: Option<PathBuf>,
}

/// What to test and how to set up the browser.
#[derive(Args)]
pub struct TargetOptions {
    /// Don't capture a screenshot of every state, which makes the test
    /// faster. The trace then has no images to inspect.
    #[arg(long)]
    pub no_screenshots: bool,
    /// Starting URL of the test. Without `--allow-url`, exploration stays on
    /// the origin's scheme, host and port. For a `file://` origin it stays on
    /// that exact file. With one or more `--allow-url` entries, those define the
    /// exploration boundary instead (include the origin there if it should
    /// remain allowed).
    pub origin: Origin,

    /// A custom specification in TypeScript or JavaScript, using the `@antithesishq/bombadil`
    /// package on NPM
    pub specification_file: Option<PathBuf>,

    /// Browser viewport width in pixels
    #[arg(long, default_value_t = DEFAULT_WIDTH)]
    pub width: u16,

    /// Browser viewport height in pixels
    #[arg(long, default_value_t = DEFAULT_HEIGHT)]
    pub height: u16,

    /// What types of JavaScript to instrument for coverage tracking.
    /// Comma-separated list of: "files", "inline".
    #[arg(long, default_value = "files,inline", value_parser = parse_instrumentation_config)]
    pub instrument_javascript: InstrumentationConfig,

    /// Extra HTTP header to send with all browser requests, in KEY=VALUE format.
    /// Can be specified multiple times. The value of a header whose name
    /// looks like a credential (such as Authorization) is redacted in the
    /// printed reproduce command.
    // Not parsed by clap, as its errors echo the rejected value.
    #[arg(long = "header", value_name = "KEY=VALUE")]
    pub headers: Vec<Secret>,

    /// Cookie to set in the browser before testing. Accepts plain NAME=VALUE
    /// (scoped to the origin) or Set-Cookie syntax with attributes such as
    /// Domain, Path, Secure, and HttpOnly. Unlike `--header`, these become real
    /// browser cookies. Can be specified multiple times. Cookie values are
    /// redacted in the printed reproduce command.
    #[arg(long = "cookie", value_name = "SET-COOKIE")]
    pub cookies: Vec<Secret>,

    /// Exploration boundary as Chrome extension match patterns, e.g.
    /// `*://*.example.com/*`. Replaces the implicit origin match pattern.
    /// For the pattern syntax, see
    /// [Match patterns](https://developer.chrome.com/docs/extensions/develop/concepts/match-patterns).
    #[arg(long = "allow-url", value_name = "MATCH_PATTERN", value_parser = MatchPattern::parse)]
    pub allow_urls: Vec<MatchPattern>,
}

#[derive(Args)]
pub struct ChromeTargetOptions {
    #[clap(flatten)]
    pub common: TargetOptions,

    /// Scaling factor of the browser viewport, mostly useful on high-DPI monitors when in headed
    /// mode
    #[arg(long, default_value_t = DEFAULT_DEVICE_SCALE_FACTOR)]
    pub device_scale_factor: f64,

    /// Comma-separated list of Chrome permissions to grant.
    #[arg(
        long,
        default_value = "local-network-access,local-network,loopback-network"
    )]
    pub chrome_grant_permissions: String,

    /// Optional virtual time policy for Chrome, used to speed up execution
    /// of timer-heavy applications. One of: Advance, Pause,
    /// PauseIfNetworkFetchesPending. With virtual time, screenshots often
    /// lag a step behind the state unless `--chrome-variant headless-shell`
    /// is used.
    #[arg(long)]
    pub chrome_virtual_time_policy: Option<VirtualTimePolicy>,
}

/// How to launch a browser managed by Bombadil.
#[derive(Args)]
pub struct ManagedBrowserOptions {
    /// Whether the browser should run in a visible window or not
    #[arg(long, default_value_t = false)]
    pub headless: bool,
    /// Disable Chromium sandboxing
    #[arg(long, default_value_t = false)]
    pub no_sandbox: bool,
    /// Which kind of Chrome/Chromium build to run. `headless-shell`
    /// (chrome-headless-shell) controls rendering frame by frame, which
    /// is faster but experimental, and implies `--headless`
    #[arg(long, value_enum)]
    pub chrome_variant: Option<ChromeVariant>,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ChromeVariant {
    Full,
    HeadlessShell,
}

impl From<ChromeVariant> for chromium::locate::ChromeVariant {
    fn from(variant: ChromeVariant) -> Self {
        match variant {
            ChromeVariant::Full => chromium::locate::ChromeVariant::Full,
            ChromeVariant::HeadlessShell => {
                chromium::locate::ChromeVariant::HeadlessShell
            }
        }
    }
}

impl ManagedBrowserOptions {
    pub fn variant(&self) -> chromium::locate::ChromeVariant {
        self.chrome_variant.unwrap_or(ChromeVariant::Full).into()
    }

    pub fn headless(&self) -> bool {
        self.headless
            || self.chrome_variant == Some(ChromeVariant::HeadlessShell)
    }

    fn debugger_options(&self) -> Result<DebuggerOptions> {
        Ok(DebuggerOptions::Managed {
            launch_options: LaunchOptions {
                executable: chromium::locate::executable(self.variant())?,
                // chrome-headless-shell has no headed mode.
                headless: self.headless(),
                no_sandbox: self.no_sandbox,
            },
        })
    }

    pub fn reproduce_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if self.headless {
            args.push("--headless".into());
        }
        if self.no_sandbox {
            args.push("--no-sandbox".into());
        }
        if self.chrome_variant == Some(ChromeVariant::HeadlessShell) {
            args.push("--chrome-variant=headless-shell".into());
        }
        args
    }
}

#[derive(Args)]
pub struct FuzzOptions {
    /// Whether to apply swarm testing to actions. Otherwise all actions are enabled.
    #[arg(long)]
    pub swarm: bool,
    /// Number of test runs to execute in parallel.
    #[arg(long, default_value = "1")]
    pub parallelism: NonZeroUsize,

    #[arg(long, value_parser = duration::parse_duration, default_value = "5m")]
    pub time_limit_fuzz: Duration,
    /// Maximum time to run an individual linear run. Accepts a number with a unit suffix:
    /// s (seconds), m (minutes), h (hours), or d (days).
    #[arg(long, value_parser = duration::parse_duration, default_value = "30s")]
    pub time_limit_run: Duration,
    /// Learned action weights (JSON) to pick actions by in the states they
    /// cover. Other states use spec weights.
    #[arg(long, value_name = "WEIGHTS_FILE")]
    pub weights: Option<PathBuf>,
    /// Steer the runs towards a goal, by weights the Quest service learned
    /// from the runs uploaded to `--quest-app` so far.
    /// The goal is passed to Quest as written, and Quest says which goals
    /// it takes: `explore`, `frontier`, `'bug(noUncaughtExceptions)'`,
    /// `'state(cart.items > 0)'`, `'increase(score)'`.
    #[arg(
        long = "goal",
        value_name = "GOAL",
        requires = "quest_app",
        conflicts_with = "weights"
    )]
    pub goals: Vec<String>,
}

#[derive(Clone)]
pub struct Origin {
    pub url: Url,
}

impl FromStr for Origin {
    type Err = url::ParseError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Url::parse(s)
            .or(Url::parse(&format!(
                "file://{}",
                std::path::absolute(s)
                    .expect("invalid path")
                    .to_str()
                    .expect("invalid path")
            )))
            .map(|url| Origin { url })
    }
}

pub fn run(command: BrowserCommand) -> Result<()> {
    match command {
        BrowserCommand::Test {
            shared,
            test_options,
            launch_options,
        } => {
            let downloads = downloads_directory()?;
            let user_data_directory = TempDir::with_prefix("user_data_")?;
            log::info!(
                "storing chromium/chrome user data in {}",
                user_data_directory.path().display()
            );

            let output_path =
                output_path::resolve_output_path(&shared.output.output_path)?;

            let browser_options =
                browser_options_from_target(&shared.target, downloads.path())?;
            let mut reproduce_command = reproduce_command(
                "browser test",
                &shared.target.common,
                &browser_options,
            );
            reproduce_command
                .args
                .extend(launch_options.reproduce_args());

            let debugger_options = launch_options.debugger_options()?;
            browser_test(
                reproduce_command,
                output_path,
                shared,
                test_options,
                browser_options,
                debugger_options,
                downloads,
            )
        }
        BrowserCommand::TestExternal {
            shared,
            test_options,
            remote_debugger,
            create_target,
        } => {
            let downloads = downloads_directory()?;
            let output_path =
                output_path::resolve_output_path(&shared.output.output_path)?;

            let browser_options = BrowserOptions {
                create_target,
                ..browser_options_from_target(&shared.target, downloads.path())?
            };
            let mut reproduce_command = reproduce_command(
                "browser test-external",
                &shared.target.common,
                &browser_options,
            );
            reproduce_command
                .args
                .push(format!("--remote-debugger {remote_debugger}"));
            if create_target {
                reproduce_command.args.push("--create-target".into());
            }

            let debugger_options =
                DebuggerOptions::External { remote_debugger };
            browser_test(
                reproduce_command,
                output_path,
                shared,
                test_options,
                browser_options,
                debugger_options,
                downloads,
            )
        }
        BrowserCommand::Fuzz {
            launch_options,
            run_shared_options,
            fuzz_options,
        } => {
            let downloads = downloads_directory()?;
            let output_path = output_path::resolve_output_path(
                &run_shared_options.output.output_path,
            )?;

            let browser_options = browser_options_from_target(
                &run_shared_options.target,
                downloads.path(),
            )?;
            let debugger_options = launch_options.debugger_options()?;
            browser_fuzz(
                output_path,
                run_shared_options,
                browser_options,
                debugger_options,
                fuzz_options,
                downloads,
            )
        }
        BrowserCommand::Shrink {
            target,
            shrink_options,
            launch_options,
        } => browser_shrink(
            target,
            shrink_options,
            launch_options,
            downloads_directory()?,
        ),
        BrowserCommand::Inspect {
            trace_path,
            port,
            no_open,
        } => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;

            runtime.block_on(inspect_server::serve(trace_path, port, !no_open))
        }
    }
}

fn parse_headers(raw: &[Secret]) -> Result<Vec<(String, HeaderValue)>> {
    let mut headers = Vec::with_capacity(raw.len());
    for (index, raw) in raw.iter().enumerate() {
        let position = index + 1;
        let Some((name, value)) = raw.expose().split_once('=') else {
            bail!("invalid --header #{position}, expected KEY=VALUE");
        };
        // Chrome rejects other names anyway, and they may contain part of
        // the value, as in `Authorization: Bearer abc=`.
        let is_token = !name.is_empty()
            && name.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || b"!#$%&'*+-.^_`|~".contains(&byte)
            });
        if !is_token {
            bail!(
                "invalid --header #{position}, the header name has characters that are not allowed"
            );
        }
        let value = HeaderValue::new(name, value.to_string());
        if value.is_secret() && value.expose() == REDACTED {
            return Err(placeholder_error(&format!("--header `{name}`")));
        }
        headers.push((name.to_string(), value));
    }
    Ok(headers)
}

fn parse_cookies(raw: &[Secret]) -> Result<Vec<BrowserCookie>> {
    let mut cookies = Vec::with_capacity(raw.len());
    for (index, raw) in raw.iter().enumerate() {
        let raw = raw.expose();
        let cookie = BrowserCookie::parse(raw).map_err(|error| {
            // Parse just `name=value` to get a name for the error message.
            let name_value = raw
                .split_once(';')
                .map_or(raw, |(name_value, _)| name_value);
            let name = BrowserCookie::parse(name_value)
                .ok()
                .map(|cookie| cookie.name);
            anyhow!("invalid {}: {error}", cookie_label(name.as_ref(), index))
        })?;
        if cookie.value.expose() == REDACTED || cookie.name.expose() == REDACTED
        {
            return Err(placeholder_error(&cookie_label(
                Some(&cookie.name),
                index,
            )));
        }
        cookies.push(cookie);
    }
    Ok(cookies)
}

/// Falls back to the cookie's position when its name can't be shown.
fn cookie_label(name: Option<&CookieName>, index: usize) -> String {
    match name {
        Some(CookieName::Plain(name)) if name != REDACTED => {
            format!("--cookie `{name}`")
        }
        _ => format!("--cookie #{}", index + 1),
    }
}

fn placeholder_error(label: &str) -> anyhow::Error {
    anyhow!(
        "{label} has the placeholder {REDACTED}, replace it with a real value"
    )
}

fn header_args(
    headers: &[(String, HeaderValue)],
) -> impl Iterator<Item = String> {
    headers.iter().map(|(name, value)| {
        format!("--header {}", shell_quote(&format!("{name}={value}")))
    })
}

fn cookie_args(cookies: &[BrowserCookie]) -> impl Iterator<Item = String> {
    cookies
        .iter()
        .map(|cookie| format!("--cookie {}", shell_quote(&cookie.to_string())))
}

fn parse_instrumentation_config(
    s: &str,
) -> std::result::Result<InstrumentationConfig, String> {
    if s.is_empty() {
        return Ok(InstrumentationConfig::none());
    }

    let mut instrument_files = false;
    let mut instrument_inline = false;

    for part in s.split(',') {
        let part = part.trim();
        match part {
            "files" => instrument_files = true,
            "inline" => instrument_inline = true,
            "" => {}
            unknown => {
                return Err(format!(
                    "unknown instrumentation target '{}', valid options are: files, inline",
                    unknown
                ));
            }
        }
    }

    Ok(InstrumentationConfig {
        instrument_files,
        instrument_inline,
    })
}

pub(crate) fn downloads_directory() -> Result<TempDir> {
    let downloads = TempDir::with_prefix("bombadil-downloads-")?;
    log::info!(
        "storing browser downloads in {}",
        downloads.path().display()
    );
    Ok(downloads)
}

fn browser_options_from_target(
    target: &ChromeTargetOptions,
    downloads_path: &Path,
) -> Result<BrowserOptions> {
    let mut options = browser_options(
        &target.common,
        downloads_path,
        &target.chrome_grant_permissions,
    )?;
    options.emulation.device_scale_factor = target.device_scale_factor;
    options.virtual_time_policy = target.chrome_virtual_time_policy.clone();
    Ok(options)
}

pub(crate) fn browser_options(
    target: &TargetOptions,
    downloads_path: &Path,
    permissions: &str,
) -> Result<BrowserOptions> {
    Ok(BrowserOptions {
        screenshots: !target.no_screenshots,
        create_target: true,
        emulation: Emulation {
            width: target.width,
            height: target.height,
            device_scale_factor: DEFAULT_DEVICE_SCALE_FACTOR,
        },
        instrumentation: target.instrument_javascript.clone(),
        allow_urls: resolve_allow_urls(target)?,
        downloads_directory: downloads_path.to_path_buf(),
        grant_permissions: permissions
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        virtual_time_policy: None,
        extra_headers: parse_headers(&target.headers)?,
        cookies: parse_cookies(&target.cookies)?,
    })
}

/// Load a user-provided specification, or use the defaults provided by Bombadil.
pub(crate) fn load_specification(path: Option<&PathBuf>) -> Specification {
    if let Some(path) = path {
        let path = if path.is_relative() && !path.starts_with(".") {
            PathBuf::from(".").join(path)
        } else {
            path.clone()
        };
        log::info!("loading specification from file: {}", path.display());
        Specification {
            module_specifier: path.display().to_string(),
        }
    } else {
        log::info!("using default specification");
        Specification {
            module_specifier: "@antithesishq/bombadil/browser/defaults"
                .to_string(),
        }
    }
}

fn coverage_components(
    shared_options: &RunSharedOptions,
) -> Option<CoverageComponents> {
    let prefixes = shared_options.coverage_components.as_ref()?;
    Some(if prefixes.is_empty() {
        CoverageComponents::AllScripts
    } else {
        CoverageComponents::ScriptPrefixes(prefixes.clone())
    })
}

fn resolve_allow_urls(target: &TargetOptions) -> Result<Vec<MatchPattern>> {
    if target.allow_urls.is_empty() {
        Ok(vec![
            MatchPattern::from_origin(&target.origin.url)
                .map_err(|reason| anyhow!("invalid allow url: {reason}"))?,
        ])
    } else {
        Ok(target.allow_urls.clone())
    }
}

pub(crate) struct ReproduceCommand {
    pub(crate) args: Vec<String>,
    /// Whether any value in `args` was redacted.
    pub(crate) redacted: bool,
}

pub(crate) fn reproduce_command(
    subcommand: &str,
    target: &TargetOptions,
    browser_options: &BrowserOptions,
) -> ReproduceCommand {
    let mut args = vec![
        subcommand.to_string(),
        shell_quote(target.origin.url.as_str()),
    ];
    if let Some(path) = &target.specification_file {
        args.push(shell_quote(&path.to_string_lossy()));
    }
    if target.no_screenshots {
        args.push("--no-screenshots".into());
    }
    let instrumentation = &browser_options.instrumentation;
    match (
        instrumentation.instrument_files,
        instrumentation.instrument_inline,
    ) {
        (true, true) => {}
        (true, false) => args.push("--instrument-javascript files".into()),
        (false, true) => args.push("--instrument-javascript inline".into()),
        (false, false) => args.push("--instrument-javascript ''".into()),
    }
    if target.width != DEFAULT_WIDTH {
        args.push(format!("--width {}", target.width));
    }
    if target.height != DEFAULT_HEIGHT {
        args.push(format!("--height {}", target.height));
    }
    let scale = browser_options.emulation.device_scale_factor;
    if (scale - DEFAULT_DEVICE_SCALE_FACTOR).abs() > f64::EPSILON {
        args.push(format!("--device-scale-factor {scale}"));
    }
    let BrowserOptions {
        extra_headers,
        cookies,
        ..
    } = browser_options;
    args.extend(header_args(extra_headers));
    args.extend(cookie_args(cookies));
    for allow_url in &target.allow_urls {
        args.push(format!("--allow-url '{allow_url}'"));
    }
    ReproduceCommand {
        args,
        redacted: !cookies.is_empty()
            || extra_headers.iter().any(|(_, value)| value.is_secret()),
    }
}

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub(crate) fn resolve_test_mode(reproduce: Option<&Path>) -> Result<TestMode> {
    match reproduce {
        None => Ok(TestMode::RandomWalk),
        Some(path) => {
            let actions: Vec<Recorded<BrowserAction>> =
                browser_trace::load_actions(path)?
                    .into_iter()
                    .map(|recorded| recorded.map(|action| action.to_internal()))
                    .collect();
            Ok(TestMode::Reproduce(Replay::new(actions)))
        }
    }
}

/// The `--coverage-symbols` file, created before the run so that a path that
/// cannot be written fails the command at its start. A thread appends each
/// block as it is registered, so a killed run leaves its table.
pub(crate) struct CoverageSymbols {
    writer: JoinHandle<io::Result<()>>,
    path: PathBuf,
}

impl CoverageSymbols {
    pub(crate) fn create(
        path: Option<&Path>,
        output_path: &Path,
        components: Option<CoverageComponents>,
    ) -> Result<(BlockRegistry, Option<Self>)> {
        let Some(path) = path else {
            let blocks = components.map_or_else(
                BlockRegistry::default,
                BlockRegistry::with_coverage_components,
            );
            return Ok((blocks, None));
        };
        if stdx::fs::same_file(path, output_path)
            || stdx::fs::same_location(path, output_path)
        {
            bail!(
                "--coverage-symbols and --output-path name the same file: {}",
                path.display()
            );
        }
        let file = File::create_new(path).with_context(|| {
            format!("creating coverage symbols file {}", path.display())
        })?;
        let (blocks, new_blocks) = BlockRegistry::with_channel(components);
        let writer = thread::Builder::new()
            .name("coverage-symbols".into())
            .spawn(move || instrumentation::write_blocks(new_blocks, file))?;
        Ok((
            blocks,
            Some(CoverageSymbols {
                writer,
                path: path.to_path_buf(),
            }),
        ))
    }

    /// Waits for the table to be written.
    pub(crate) fn finish(self, blocks: &BlockRegistry) -> Result<()> {
        blocks.close();
        self.writer
            .join()
            .expect("coverage symbols writer panicked")
            .with_context(|| {
                format!("writing coverage symbols to {}", self.path.display())
            })
    }
}

fn browser_test(
    reproduce_command: ReproduceCommand,
    output_path: PathBuf,
    mut shared_options: RunSharedOptions,
    test_options: TestOptions,
    browser_options: BrowserOptions,
    debugger_options: DebuggerOptions,
    downloads: TempDir,
) -> Result<()> {
    let mode = resolve_test_mode(test_options.reproduce.as_deref())?;
    let quest = quest::Session::start(
        &shared_options.quest,
        &[],
        &mut shared_options.coverage_components,
        &mut shared_options.output.coverage_symbols_path,
        &mut shared_options.action_templates.action_templates_path,
    )?;
    let (blocks, coverage_symbols) = CoverageSymbols::create(
        shared_options.output.coverage_symbols_path.as_deref(),
        &output_path,
        coverage_components(&shared_options),
    )?;
    let action_templates =
        ActionTemplates::create(&shared_options.action_templates)?;
    let specification = load_specification(
        shared_options.target.common.specification_file.as_ref(),
    );

    let is_reproduce = test_options.reproduce.is_some();

    if let Some(duration) = test_options.time_limit {
        log::info!(
            "test time limit set to {}",
            duration::format_duration(duration)
        );
    }

    let allow_urls = browser_options.allow_urls.clone();
    let origin = shared_options.target.common.origin.url;

    let driver = BrowserDriver {
        origin,
        browser_options,
        debugger_options,
        blocks: blocks.clone(),
        specification_bundle: Arc::from(bundle(
            ".",
            &specification.module_specifier,
        )?),
    };

    let trace_writer = FileTraceWriter::initialize(
        output_path.clone(),
        shared_options.output.output_path_overwrite,
    )?;
    let result = run_test(
        Verifier::new(&driver.specification_bundle)?,
        driver,
        trace_writer,
        test_strategy(
            mode,
            allow_urls,
            shared_options.output.exit_on_violation,
        ),
        test_options.time_limit,
        action_templates.as_ref().map(ActionTemplates::registry),
    );
    blocks.log_ids_shared();
    let written =
        coverage_symbols.map_or(Ok(()), |symbols| symbols.finish(&blocks));
    let result = output_path::or_logged(result, written);
    let written = action_templates.map_or(Ok(()), ActionTemplates::finish);
    let (test_result, interrupt) = output_path::or_logged(result, written)?;

    finish_test(
        test_result,
        &output_path,
        is_reproduce,
        reproduce_command,
        downloads,
        quest.map(|session| (session, interrupt)),
    )
}

pub(crate) fn finish_test(
    test_result: TestResult,
    output_path: &Path,
    is_reproduce: bool,
    reproduce_command: ReproduceCommand,
    downloads: TempDir,
    quest: Option<(quest::Session, Interrupt)>,
) -> Result<()> {
    let heading = {
        let TestResult {
            exit_reason,
            violations_count,
        } = test_result;

        let findings = match violations_count {
            0 => "".into(),
            1 => ", finding 1 violation".into(),
            n => format!(", finding {n} violations"),
        };

        let heading = styled::bold(match exit_reason {
            ExitReason::ExitOnViolation => {
                format!("Test finished{findings}!",)
            }
            ExitReason::TimeLimit => {
                format!("Test finished after time limit{findings}!")
            }
            ExitReason::Stalled => {
                format!("Test stopped after the browser stalled{findings}!")
            }
            ExitReason::Interrupted => {
                format!("Test was interrupted by SIGINT{findings}!",)
            }
            ExitReason::Reproduced => {
                format!("Reproduction finished{findings}!",)
            }
            ExitReason::AllDefinite => {
                format!("Test finished with all properties definite{findings}!")
            }
        });

        styled::red(heading).when(violations_count > 0)
    };

    let output_display = shell_quote(&output_path.to_string_lossy());
    let inspect_command =
        styled::italic(format!("bombadil browser inspect {output_display}"));
    println!(
        "\n{heading}\n\nInspect the test results using:\
         \n\n  {inspect_command}\n",
    );
    if !is_reproduce {
        let command = styled::italic(format!(
            "bombadil {} --reproduce {output_display}",
            reproduce_command.args.join(" "),
        ));
        println!(
            "Reproduce this test using:\
             \n\n  {command}\n",
        );
        if reproduce_command.redacted {
            println!("Replace {REDACTED} with real values.\n");
        }
    }
    downloads.close()?;
    if let Some((quest, interrupt)) = quest {
        interrupt.quit_on_next();
        quest.finish([output_path.to_owned()]);
    }

    if test_result.violations_count > 0 {
        std::process::exit(2);
    }
    if let ExitReason::Stalled = test_result.exit_reason {
        std::process::exit(1);
    }

    Ok(())
}

fn browser_fuzz(
    output_path: PathBuf,
    mut shared_options: RunSharedOptions,
    browser_options: BrowserOptions,
    debugger_options: DebuggerOptions,
    fuzz_options: FuzzOptions,
    downloads: TempDir,
) -> Result<()> {
    if antithesis::is_in_guest() {
        bail!(
            "bombadil fuzzing mode is not available in antithesis; use `test` or `test-external`"
        );
    };

    let quest = quest::Session::start(
        &shared_options.quest,
        &fuzz_options.goals,
        &mut shared_options.coverage_components,
        &mut shared_options.output.coverage_symbols_path,
        &mut shared_options.action_templates.action_templates_path,
    )?;
    let (blocks, coverage_symbols) = CoverageSymbols::create(
        shared_options.output.coverage_symbols_path.as_deref(),
        &output_path,
        coverage_components(&shared_options),
    )?;
    let action_templates =
        ActionTemplates::create(&shared_options.action_templates)?;
    let specification = load_specification(
        shared_options.target.common.specification_file.as_ref(),
    );

    let weights = match quest.as_ref().and_then(quest::Session::weights) {
        Some(weights) => Some(Arc::new(
            Weights::<BrowserActionTemplate>::parse(weights)
                .context("parsing the weights Quest served")?,
        )),
        None => fuzz_options
            .weights
            .as_deref()
            .map(Weights::<BrowserActionTemplate>::load)
            .transpose()?,
    };

    let interrupt = Interrupt::install()?;

    let specification_bundle: Arc<str> =
        Arc::from(bundle(".", &specification.module_specifier)?);

    let output_writer = FileOutputWriter {
        root_path: output_path.clone(),
        overwrite: shared_options.output.output_path_overwrite,
    };

    let allow_urls = browser_options.allow_urls.clone();
    let driver = Arc::new(BrowserDriver {
        origin: shared_options.target.common.origin.url,
        browser_options,
        debugger_options,
        specification_bundle: specification_bundle.clone(),
        blocks: blocks.clone(),
    });

    let result = fuzzer::fuzz(fuzzer::FuzzOptions {
        rng: AntithesisRng,
        driver,
        specification_bundle,
        strategy: move || TestStrategy {
            rng: AntithesisRng,
            mode: TestMode::RandomWalk,
            exit_on_violation: false,
            test_start: None,
            deadline: None,
            violations_count: 0,
            allow_urls: allow_urls.clone(),
            quiet: true,
        },
        weights,
        interrupted: interrupt.flag(),
        time_limit_fuzz: fuzz_options.time_limit_fuzz,
        time_limit_run: fuzz_options.time_limit_run,
        swarm: fuzz_options.swarm,
        parallelism: fuzz_options.parallelism,
        exit_on_violation: shared_options.output.exit_on_violation,
        output_writer,
        templates: action_templates
            .as_ref()
            .map(|templates| templates.registry().clone()),
    });
    blocks.log_ids_shared();
    let written =
        coverage_symbols.map_or(Ok(()), |symbols| symbols.finish(&blocks));
    let result = output_path::or_logged(result, written);
    let written = action_templates.map_or(Ok(()), ActionTemplates::finish);
    let result = output_path::or_logged(result, written)?;

    print!(
        "{}",
        fuzz_report::render(&result, &output_path, "bombadil browser inspect")
    );
    downloads.close()?;
    if let Some(quest) = quest {
        // Run ids count up from zero. A run that failed to start has no
        // trace.
        let traces = (0..result.runs_count)
            .map(|run| bombadil_trace::numbered_trace_path(&output_path, run))
            .filter(|trace| trace.exists());
        interrupt.quit_on_next();
        quest.finish(traces);
    }

    fuzz_report::exit(&result)
}

pub(crate) fn test_strategy(
    mode: TestMode,
    allow_urls: Vec<MatchPattern>,
    exit_on_violation: bool,
) -> TestStrategy<AntithesisRng> {
    TestStrategy {
        rng: AntithesisRng,
        mode,
        exit_on_violation,
        test_start: None,
        deadline: None,
        violations_count: 0,
        allow_urls,
        quiet: false,
    }
}

pub(crate) fn run_test<D: InterfaceDriver>(
    verifier: Verifier,
    driver: D,
    trace_writer: FileTraceWriter,
    mut strategy: TestStrategy<AntithesisRng>,
    time_limit: Option<Duration>,
    templates: Option<&TemplateRegistry>,
) -> Result<(TestResult, Interrupt)>
where
    D::Session: bombadil::driver::InterfaceSession<
            Action = BrowserAction,
            ActionTemplate = BrowserActionTemplate,
        >,
    <D::Session as bombadil::driver::InterfaceSession>::State:
        AsRef<bombadil_browser::browser::state::CapturedState>,
{
    let interrupt = Interrupt::install()?;

    bombadil_browser::runner::launch(
        driver,
        verifier,
        &mut strategy,
        trace_writer,
        templates,
        interrupt.flag(),
        time_limit,
    )
    .map(|result| (result, interrupt))
}

fn browser_shrink(
    target: ChromeTargetOptions,
    shrink_options: ShrinkOptions,
    launch_options: ManagedBrowserOptions,
    downloads: TempDir,
) -> Result<()> {
    // Check the trace before looking for a browser to run it in.
    let options = shrink_options.resolve(browser_trace::load_trace_actions)?;
    let debugger_options = launch_options.debugger_options()?;
    let specification =
        load_specification(target.common.specification_file.as_ref());
    let browser_options =
        browser_options_from_target(&target, downloads.path())?;
    let allow_urls = browser_options.allow_urls.clone();
    let blocks = BlockRegistry::default();
    let specification_bundle: Arc<str> =
        Arc::from(bundle(".", &specification.module_specifier)?);
    let driver = Arc::new(BrowserDriver {
        origin: target.common.origin.url.clone(),
        browser_options,
        debugger_options,
        specification_bundle: specification_bundle.clone(),
        blocks: blocks.clone(),
    });

    let result = bombadil::shrink::shrink(bombadil::shrink::ShrinkOptions {
        driver,
        specification_bundle,
        strategy: move || TestStrategy {
            rng: AntithesisRng,
            mode: TestMode::RandomWalk,
            exit_on_violation: false,
            test_start: None,
            deadline: None,
            violations_count: 0,
            allow_urls: allow_urls.clone(),
            quiet: true,
        },
        trace_writer: |path| FileTraceWriter::initialize(path, false),
        trace: options.trace.map_actions(|action| action.to_internal()),
        property_name: options.property_name,
        output_path: options.output_path.clone(),
        output_path_overwrite: options.output_path_overwrite,
        parallelism: options.parallelism,
        interrupted: options.interrupted,
        time_limit: options.time_limit,
        settings: options.settings,
    });
    blocks.log_ids_shared();
    let result = result?;
    shrink::print_result(&result);
    println!(
        "Inspect the shrunk trace using:\n\n  {}\n",
        styled::italic(format_args!(
            "bombadil browser inspect {}",
            shell_quote(&options.output_path.to_string_lossy())
        ))
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use hegel::{
        TestCase,
        generators::{booleans, integers, optional, sampled_from, text, vecs},
    };

    fn secrets<Raw: AsRef<str>>(raw: &[Raw]) -> Vec<Secret> {
        raw.iter()
            .map(|raw| raw.as_ref().to_string().into())
            .collect()
    }

    /// Splits the command the way `sh` would.
    fn shell_words(command: &str) -> Vec<String> {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s\\0' {command}"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_string)
            .collect()
    }

    /// A valid header name, often a secret one.
    #[hegel::composite]
    fn header_name(tc: &TestCase) -> String {
        let token = || {
            text().alphabet("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!#$%&'*+-.^_`|~")
        };
        let part = tc.draw(sampled_from(vec!["x", "auth", "Cookie", "KEY"]));
        format!("{}{part}{}", tc.draw(token()), tc.draw(token()))
    }

    /// See: https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Set-Cookie#cookie-namecookie-value
    #[hegel::composite]
    fn cookie_name(tc: &TestCase) -> String {
        tc.draw(
            text()
                .min_size(1)
                .min_codepoint(0x21)
                .max_codepoint(0x7E)
                .exclude_characters("()<>@,;:\\\"/[]?={}"),
        )
    }

    #[hegel::composite]
    fn cookie_raw(tc: &TestCase) -> String {
        // An empty or `=`-only value makes the name secret too, and without
        // `<` a value is never the placeholder.
        let value = if tc.draw(booleans()) {
            tc.draw(text().exclude_characters(";<"))
        } else {
            tc.draw(sampled_from(vec!["", "=", "=="])).to_string()
        };
        let mut raw = format!("{}={value}", tc.draw(cookie_name()));
        // Parsing unquotes and trims attribute values, so only draw ones
        // that survive that unchanged.
        let attribute = || {
            optional(
                text()
                    .min_size(1)
                    .min_codepoint('a' as u32)
                    .max_codepoint('z' as u32),
            )
        };
        if let Some(domain) = tc.draw(attribute()) {
            raw.push_str(&format!("; Domain={domain}"));
        }
        if let Some(path) = tc.draw(attribute()) {
            raw.push_str(&format!("; Path=/{path}"));
        }
        if tc.draw(booleans()) {
            raw.push_str("; Secure");
        }
        if tc.draw(booleans()) {
            raw.push_str("; HttpOnly");
        }
        raw
    }

    #[hegel::test]
    fn header_args_redact_secret_values(tc: TestCase) {
        // No NUL, which a shell argument can't hold, and no `<`, so a value
        // is never the placeholder.
        let value = || text().exclude_characters("\0<");
        let raw: Vec<(String, String)> =
            tc.draw(vecs(hegel::tuples!(header_name(), value())).min_size(1));

        let headers = parse_headers(&secrets(
            &raw.iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>(),
        ))
        .unwrap();
        let args: Vec<String> = header_args(&headers).collect();
        let words = shell_words(&args.join(" "));

        assert_eq!(words.len(), 2 * raw.len());
        for (index, (name, value)) in raw.iter().enumerate() {
            let header = &headers[index].1;
            assert_eq!(header.expose(), value);
            let printed = if header.is_secret() { REDACTED } else { value };
            assert_eq!(words[2 * index], "--header");
            assert_eq!(words[2 * index + 1], format!("{name}={printed}"));
        }
    }

    #[hegel::test]
    fn cookie_args_parse_back_redacted(tc: TestCase) {
        let raw: Vec<String> = tc.draw(vecs(cookie_raw()).min_size(1));

        let cookies = parse_cookies(&secrets(&raw)).unwrap();
        let args: Vec<String> = cookie_args(&cookies).collect();
        let words = shell_words(&args.join(" "));

        assert_eq!(words.len(), 2 * raw.len());
        for (index, cookie) in cookies.into_iter().enumerate() {
            assert_eq!(words[2 * index], "--cookie");
            assert_eq!(
                BrowserCookie::parse(&words[2 * index + 1]).unwrap(),
                BrowserCookie {
                    name: CookieName::Plain(cookie.name.to_string()),
                    value: REDACTED.to_string().into(),
                    ..cookie
                }
            );
        }
    }

    #[hegel::test]
    fn header_placeholder_is_rejected_if_secret(tc: TestCase) {
        let name = tc.draw(header_name());
        let is_secret = HeaderValue::new(&name, String::new()).is_secret();
        let result = parse_headers(&secrets(&[format!("{name}={REDACTED}")]));
        assert_eq!(result.is_err(), is_secret);
    }

    #[hegel::test]
    fn cookie_placeholder_is_rejected(tc: TestCase) {
        let name = tc.draw(cookie_name());
        let raw = if tc.draw(booleans()) {
            format!("{name}=\"{REDACTED}\"; Secure")
        } else {
            format!("{name}={REDACTED}")
        };
        let error = parse_cookies(&secrets(&[raw])).unwrap_err().to_string();
        assert!(error.contains(&format!("--cookie `{name}`")), "{error}");
    }

    #[test]
    fn rejected_credentials_are_not_in_the_error() {
        let checked = |error: anyhow::Error| {
            let error = error.to_string();
            assert!(!error.contains("s3cr3t"), "{error}");
            error
        };
        let header =
            |raw: &[&str]| checked(parse_headers(&secrets(raw)).unwrap_err());
        let cookie =
            |raw: &[&str]| checked(parse_cookies(&secrets(raw)).unwrap_err());

        assert!(header(&["A=b", "Bearer s3cr3t"]).contains("--header #2"));
        assert!(header(&["A=b", "Cookie: id=s3cr3t"]).contains("--header #2"));
        assert!(header(&["s3cr3t =x", "A=b"]).contains("--header #1"));
        assert!(cookie(&["a=b", "s3cr3t"]).contains("--cookie #2"));
        assert!(cookie(&["a=b", "s3cr3t; Path=/"]).contains("--cookie #2"));
        assert!(cookie(&["id=s3cr3t; s3cr3t"]).contains("--cookie `id`"));
        assert!(cookie(&["id=s3cr3t; Expires=s3cr3t"]).contains("expires"));
        assert!(cookie(&["a=b", "s3cr3t=; Foo"]).contains("--cookie #2"));
        assert!(cookie(&["a=b", "s3cr3t==; Foo"]).contains("--cookie #2"));
        // What the reproduce command prints for a cookie with a secret name.
        for value in ["<redacted>", "x", ""] {
            let raw = format!("<redacted>={value}; Path=/");
            assert!(cookie(&["a=b", &raw]).contains("--cookie #2"));
        }
    }

    #[test]
    fn reproduce_preserves_javascript_instrumentation() {
        let parse = |args: Vec<String>| {
            let cli = crate::Cli::parse_from(args);
            let crate::Command::Browser {
                command: BrowserCommand::Test { shared, .. },
            } = cli.command
            else {
                unreachable!()
            };
            shared.target.common
        };
        for mode in ["", "files", "inline", "files,inline"] {
            let target = parse(shell_words(&format!(
                "bombadil browser test https://example.com --instrument-javascript '{mode}'"
            )));
            let options = browser_options(&target, Path::new("."), "").unwrap();
            let command = reproduce_command("browser test", &target, &options);
            let replay = parse(shell_words(&format!(
                "bombadil {}",
                command.args.join(" ")
            )));
            assert_eq!(
                replay.instrument_javascript,
                target.instrument_javascript
            );
        }
    }

    fn coverage_components(
        argument: String,
    ) -> Result<Option<Vec<String>>, clap::Error> {
        let cli = crate::Cli::try_parse_from([
            "bombadil",
            "browser",
            "test",
            &argument,
            "https://example.com",
        ])?;
        let crate::Command::Browser {
            command: BrowserCommand::Test { shared, .. },
        } = cli.command
        else {
            unreachable!()
        };
        assert_eq!(
            shared.target.common.origin.url.as_str(),
            "https://example.com/"
        );
        Ok(shared.coverage_components)
    }

    #[hegel::composite]
    fn script_prefixes(tc: &TestCase) -> Vec<String> {
        tc.draw_silent(vecs(text()))
            .into_iter()
            .map(|text| format!("/{}", text.replace(',', "")))
            .collect()
    }

    #[hegel::test]
    fn coverage_components_takes_prefixes_and_leaves_the_origin(tc: TestCase) {
        let prefixes = tc.draw(script_prefixes());
        let argument = if prefixes.is_empty() {
            "--coverage-components".to_string()
        } else {
            format!("--coverage-components={}", prefixes.join(","))
        };
        assert_eq!(coverage_components(argument).unwrap(), Some(prefixes));
    }

    #[hegel::test]
    fn coverage_components_rejects_an_empty_prefix(tc: TestCase) {
        let mut prefixes = tc.draw(script_prefixes());
        let index = tc.draw(integers().max_value(prefixes.len()));
        prefixes.insert(index, String::new());
        let argument = format!("--coverage-components={}", prefixes.join(","));
        assert!(coverage_components(argument).is_err());
    }

    const BLOCK_ROW: &str = "{\"id\":7,\"script\":\"/app.js\",\"function\":\"<top>\",\"line\":1,\"column\":0}\n";

    fn block() -> instrumentation::Block {
        instrumentation::Block {
            id: 7,
            script: "/app.js".into(),
            function: "<top>".into(),
            line: 1,
            column: 0,
            source: None,
            source_line: None,
            vendor: false,
        }
    }

    #[test]
    fn coverage_symbols_never_replace_a_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("blocks.jsonl");
        let trace_path = directory.path().join("trace.bin");
        let create = |path: &Path| {
            CoverageSymbols::create(Some(path), &trace_path, None)
        };

        assert!(create(&path).unwrap().1.is_some());
        assert!(create(&path).is_err());
        assert!(
            create(&directory.path().join("missing/blocks.jsonl")).is_err()
        );

        let is_trace = |path: &Path| {
            let error = create(path).err().unwrap().to_string();
            assert!(error.contains("name the same file"), "{error}");
        };
        let alias = directory.path().join(".").join("trace.bin");
        is_trace(&trace_path);
        is_trace(&alias);
        assert!(!trace_path.exists());
        std::fs::write(&trace_path, "trace").unwrap();
        let link = directory.path().join("link.bin");
        std::fs::hard_link(&trace_path, &link).unwrap();
        is_trace(&alias);
        is_trace(&link);
        assert_eq!(std::fs::read_to_string(&trace_path).unwrap(), "trace");
    }

    #[test]
    fn coverage_symbols_are_written_as_blocks_are_registered() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("blocks.jsonl");
        let (blocks, symbols) =
            CoverageSymbols::create(Some(&path), Path::new("trace.bin"), None)
                .unwrap();
        blocks.register([block()]);

        // The block is on disk before the run ends, in case it is killed.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::fs::metadata(&path).unwrap().len() == 0 {
            assert!(std::time::Instant::now() < deadline, "nothing written");
            thread::yield_now();
        }

        symbols.unwrap().finish(&blocks).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), BLOCK_ROW);
    }
}

use std::sync::Arc;

use anyhow::{Result, bail};
use bombadil::specification::bundler::bundle;
use bombadil::specification::verifier::Verifier;
use bombadil_bidi::launch::{self, BrowserKind, ConnectOptions, LaunchOptions};
use bombadil_browser::chromium::locate;
use bombadil_browser::trace::writer::FileTraceWriter;
use clap::Args;
use url::Url;

use crate::browser::{
    self, CoverageSymbols, ManagedBrowserOptions, TargetOptions, TestOptions,
    downloads_directory, finish_test, load_specification, shell_quote,
};
use crate::{duration, output_path};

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
    /// (EXPERIMENTAL) Run a test with a browser managed by Bombadil
    #[command(after_help = TEST_EXAMPLES)]
    Test {
        #[clap(flatten)]
        options: BidiRunOptions,
        /// Browser to run. Set FIREFOX, CHROMEDRIVER or LADYBIRD_WEBDRIVER to override PATH lookup.
        #[arg(long, value_enum, default_value_t = Browser::Chromium)]
        browser: Browser,
        #[clap(flatten)]
        launch_options: ManagedBrowserOptions,
    },
    /// (EXPERIMENTAL) Run a test with an externally managed browser or
    /// WebDriver server
    #[command(after_help = TEST_EXTERNAL_EXAMPLES)]
    TestExternal {
        #[clap(flatten)]
        options: BidiRunOptions,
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
    Ladybird,
}

#[derive(Args)]
pub struct BidiRunOptions {
    #[clap(flatten)]
    target: TargetOptions,
    #[clap(flatten)]
    output: browser::RunOptions,
    #[clap(flatten)]
    test: TestOptions,
    /// Comma-separated list of permissions to grant to the origin, by their
    /// Permissions API names, e.g. "geolocation"
    #[arg(long, default_value = "")]
    pub grant_permissions: String,
}

pub fn run(command: Command) -> Result<()> {
    match command {
        Command::Test {
            options,
            browser,
            launch_options,
        } => {
            let mut reproduce = launch_options.reproduce_args();
            if browser != Browser::Chromium
                && (launch_options.chrome_variant.is_some()
                    || launch_options.no_sandbox)
            {
                bail!(
                    "--chrome-variant and --no-sandbox require --browser chromium"
                );
            }
            let (kind, executable) = match browser {
                Browser::Chromium => (
                    BrowserKind::Chromium {
                        chromedriver: launch::locate(
                            "CHROMEDRIVER",
                            "chromedriver",
                        )?,
                        no_sandbox: launch_options.no_sandbox,
                    },
                    locate::executable(launch_options.variant())?,
                ),
                Browser::Firefox => {
                    reproduce.push("--browser firefox".into());
                    (
                        BrowserKind::Firefox,
                        launch::locate("FIREFOX", "firefox")?,
                    )
                }
                Browser::Ladybird => {
                    reproduce.push("--browser ladybird".into());
                    (
                        BrowserKind::Ladybird,
                        launch::locate("LADYBIRD_WEBDRIVER", "WebDriver")?,
                    )
                }
            };
            let connect_options = ConnectOptions::Managed(LaunchOptions {
                kind,
                executable,
                headless: launch_options.headless(),
                width: options.target.width,
                height: options.target.height,
            });
            test(options, connect_options, true, reproduce)
        }
        Command::TestExternal {
            options,
            remote,
            create_target,
        } => {
            let mut reproduce =
                vec![format!("--remote {}", shell_quote(remote.as_str()))];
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

fn test(
    options: BidiRunOptions,
    connect_options: ConnectOptions,
    create_target: bool,
    launch_args: Vec<String>,
) -> Result<()> {
    let downloads = downloads_directory()?;
    let mut bidi_options = browser::browser_options(
        &options.target,
        downloads.path(),
        &options.grant_permissions,
    )?;
    bidi_options.create_target = create_target;
    let allow_urls = bidi_options.allow_urls.clone();
    let subcommand = match connect_options {
        ConnectOptions::Managed(_) => "bidi test",
        ConnectOptions::External(_) => "bidi test-external",
    };
    let mut reproduce =
        browser::reproduce_command(subcommand, &options.target, &bidi_options);
    reproduce.args.extend(launch_args);
    let specification =
        load_specification(options.target.specification_file.as_ref());
    if !options.grant_permissions.is_empty() {
        reproduce.args.push(format!(
            "--grant-permissions {}",
            shell_quote(&options.grant_permissions)
        ));
    }
    let mode =
        crate::browser::resolve_test_mode(options.test.reproduce.as_deref())?;
    if let Some(time_limit) = options.test.time_limit {
        log::info!(
            "test time limit set to {}",
            duration::format_duration(time_limit)
        );
    }

    let specification_bundle: Arc<str> =
        Arc::from(bundle(".", &specification.module_specifier)?);
    let verifier = Verifier::new(&specification_bundle)?;
    let output_path =
        output_path::resolve_output_path(&options.output.output_path)?;
    let (blocks, symbols_writer) = CoverageSymbols::create(
        options.output.coverage_symbols_path.as_deref(),
        &output_path,
        None,
    )?;
    let trace_writer = FileTraceWriter::initialize(
        output_path.clone(),
        options.output.output_path_overwrite,
    )?;

    let driver = bombadil_bidi::driver::BidiDriver {
        origin: options.target.origin.url,
        options: bidi_options,
        connect_options,
        blocks: blocks.clone(),
        specification_bundle,
    };
    let result = crate::browser::run_test(
        verifier,
        driver,
        trace_writer,
        browser::test_strategy(
            mode,
            allow_urls,
            options.output.exit_on_violation,
        ),
        options.test.time_limit,
        None,
    );
    blocks.log_ids_shared();
    let written =
        symbols_writer.map_or(Ok(()), |writer| writer.finish(&blocks));
    finish_test(
        output_path::or_logged(result, written)?.0,
        &output_path,
        options.test.reproduce.is_some(),
        reproduce,
        downloads,
        None,
    )
}

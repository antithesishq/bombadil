use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime};

use antithesis_sdk::random::AntithesisRng;
use anyhow::{Result, anyhow, bail};
use bombadil::driver::{InterfaceDriver, RunId};
use bombadil::model::Weights;
use bombadil::replay::Replay;
use bombadil::specification::bundler::bundle_with_inputs;
use bombadil::specification::verifier::Verifier;
use bombadil::{antithesis, fuzzer, runner};
use bombadil_rpc::action::ExternalActionTemplate;
use bombadil_rpc::driver::ExternalDriver;
use bombadil_rpc::trace::{
    ExternalOutputWriter, ExternalTraceWriter, check_output, load_trace_actions,
};
use bombadil_rpc::{ExitReason, ExternalStrategy, ExternalTestMode};

use crate::action_templates::{ActionTemplates, ActionTemplatesOptions};
use crate::duration;
use crate::fuzz_report;
use crate::interrupt::Interrupt;
use crate::output_path::{or_logged, resolve_output_path};
use crate::shrink::{self, ShrinkOptions};

const EXAMPLES: &str = "\
Examples:
  # Test an app through its driver, which Bombadil starts as a child process
  bombadil external test --specification app.spec.ts -- ./my-driver --device emulator-5554

  # Fuzz with four drivers in parallel for ten minutes
  bombadil external fuzz --specification app.spec.ts --parallelism 4 --time-limit-fuzz 10m -- ./my-driver
";

/// The external driver and the specification to test it against.
#[derive(clap::Args)]
pub struct DriverArgs {
    /// Path to a TypeScript specification file (uses the
    /// `@antithesishq/bombadil/external` API).
    #[arg(long = "specification")]
    specification_file: PathBuf,
    /// The driver program to run. Everything after `--` is forwarded as
    /// program + arguments. The driver speaks the external driver
    /// protocol on its stdin and stdout.
    #[clap(trailing_var_arg = true, required = true)]
    command: Vec<String>,
}

impl DriverArgs {
    fn driver(
        self,
        interrupted: Arc<AtomicBool>,
        limit: Option<Duration>,
        output: &Path,
        input: Option<&PathBuf>,
        templates: Option<&PathBuf>,
    ) -> Result<(ExternalDriver, Vec<PathBuf>)> {
        let Some((program, arguments)) = self.command.split_first() else {
            bail!("expected `<program> [args...]` after `--`");
        };
        // Prepend "./" to relative paths so the bundler treats them as
        // paths rather than bare specifiers.
        let path = &self.specification_file;
        let path = if path.is_relative() && !path.starts_with(".") {
            PathBuf::from(".").join(path)
        } else {
            path.clone()
        };
        let (bundle, mut protected) =
            bundle_with_inputs(".", &path.display().to_string())
                .map_err(|e| anyhow!("bundle failed: {e}"))?;
        if program.contains('/') {
            protected.push(program.into());
        } else {
            // Command searches PATH at spawn time, after templates are opened.
            let path = std::env::var_os("PATH")
                .unwrap_or_else(|| "/usr/bin:/bin".into());
            protected.extend(
                std::env::split_paths(&path)
                    .map(|dir| dir.join(program))
                    .filter(|p| p.is_file()),
            );
        }
        // Interpreted drivers (`sh driver.sh`) read their script from an
        // argument.
        protected.extend(
            arguments.iter().map(PathBuf::from).filter(|p| p.is_file()),
        );
        protected.extend(input.cloned());
        if let Some(table) = templates {
            check_output(table, &protected)?;
            protected.push(table.clone());
        }
        check_output(output, &protected)?;
        let driver = ExternalDriver {
            interrupted,
            deadline: limit.map(|limit| Instant::now() + limit),
            specification_bundle: bundle.into(),
            program: program.clone(),
            arguments: arguments.to_vec(),
        };
        Ok((driver, protected))
    }
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// (EXPERIMENTAL) Test an app through an external driver
    #[command(after_help = EXAMPLES)]
    Test {
        /// Whether to exit the test when first failing property is found (useful in development and CI)
        #[arg(long)]
        exit_on_violation: bool,
        /// Maximum time to run the test. Accepts a number with a unit suffix:
        /// s (seconds), m (minutes), h (hours), or d (days).
        #[arg(long, value_parser = duration::parse_duration)]
        time_limit: Option<Duration>,
        /// Trace FILE to write (any filename). Defaults to a unique file
        /// in system temp. Parent directories must already exist.
        #[arg(long)]
        output_path: Option<PathBuf>,
        /// Overwrite any existing trace at `--output-path`.
        #[arg(long)]
        output_path_overwrite: bool,
        /// Reproduce a previous test run from a trace FILE (not a directory).
        #[arg(long, value_name = "TRACE_FILE")]
        reproduce: Option<PathBuf>,
        #[clap(flatten)]
        action_templates: ActionTemplatesOptions,
        #[clap(flatten)]
        driver: DriverArgs,
    },
    /// (EXPERIMENTAL) Fuzz (running many short test runs) an app through an
    /// external driver
    Fuzz {
        /// Whether to exit the test when first failing property is found (useful in development and CI)
        #[arg(long)]
        exit_on_violation: bool,
        /// Maximum time to run an individual test run. Accepts a number with a unit suffix:
        /// s (seconds), m (minutes), h (hours), or d (days).
        #[arg(long, value_parser = duration::parse_duration, default_value = "10s")]
        time_limit_run: Duration,
        /// Maximum time to run the full fuzzing campaign. Accepts a number with a unit suffix:
        /// s (seconds), m (minutes), h (hours), or d (days).
        #[arg(long, value_parser = duration::parse_duration, default_value = "5m")]
        time_limit_fuzz: Duration,
        /// Whether to apply swarm testing to actions. Otherwise all actions are enabled.
        #[arg(long)]
        swarm: bool,
        /// Number of test runs to execute in parallel, each with its own
        /// driver process.
        #[arg(long, default_value = "1")]
        parallelism: NonZeroUsize,
        /// Learned action weights (JSON) for states they cover.
        #[arg(long)]
        weights: Option<PathBuf>,
        /// Trace file base: run.bin writes sibling files run-0.bin,
        /// run-1.bin, etc. Defaults to a unique base in system temp.
        #[arg(long)]
        output_path: Option<PathBuf>,
        /// Overwrite any existing traces at `--output-path`.
        #[arg(long)]
        output_path_overwrite: bool,
        #[clap(flatten)]
        action_templates: ActionTemplatesOptions,
        #[clap(flatten)]
        driver: DriverArgs,
    },
    /// (EXPERIMENTAL) Shrink a trace with a property violation into a
    /// smaller one that still violates it
    Shrink {
        #[clap(flatten)]
        shrink_options: ShrinkOptions,
        #[clap(flatten)]
        driver: DriverArgs,
    },
}

pub fn run(command: Command) -> Result<()> {
    match command {
        Command::Test {
            exit_on_violation,
            time_limit,
            output_path,
            output_path_overwrite,
            reproduce,
            action_templates,
            driver,
        } => {
            let interrupted = Interrupt::install()?.flag();
            let output_path = resolve_output_path(&output_path)?;
            let (driver, _) = driver.driver(
                interrupted.clone(),
                time_limit,
                &output_path,
                reproduce.as_ref(),
                action_templates.action_templates_path.as_ref(),
            )?;
            let mode = match reproduce {
                Some(path) => ExternalTestMode::Reproduce(Replay::new(
                    load_trace_actions(&path)?.actions,
                )),
                None => ExternalTestMode::RandomWalk,
            };
            let verifier = Verifier::new(&driver.specification_bundle)?;
            let action_templates = ActionTemplates::create(&action_templates)?;
            let mut session = driver.new_session(RunId::default())?;
            let mut strategy = ExternalStrategy {
                rng: AntithesisRng,
                mode,
                test_start: None,
                violations_count: 0,
                not_applied_count: 0,
                exit_on_violation,
                deadline: driver.deadline.map(|end| {
                    SystemTime::now()
                        + end.saturating_duration_since(Instant::now())
                }),
                quiet: false,
            };
            let mut trace_writer = ExternalTraceWriter::initialize(
                output_path.clone(),
                output_path_overwrite,
            )?;
            let result = runner::run(
                &mut session,
                &mut strategy,
                verifier,
                &mut trace_writer,
                action_templates.as_ref().map(ActionTemplates::registry),
                None,
                interrupted,
            );
            let written =
                action_templates.map_or(Ok(()), ActionTemplates::finish);
            let exit_reason = or_logged(result, written).inspect_err(|_| {
                eprintln!("Trace written to: {}", output_path.display());
            })?;
            println!(
                "\n{}",
                match exit_reason {
                    ExitReason::ExitOnViolation => "Exited due to violation",
                    ExitReason::TimeLimit => "Exited after time limit hit",
                    ExitReason::Stalled => "Exited after the driver stalled",
                    ExitReason::Interrupted => "Interrupted",
                    ExitReason::Reproduced => {
                        "Exited after reproduction finished"
                    }
                    ExitReason::AllDefinite => {
                        "Exited as all properties are definite"
                    }
                }
            );
            println!("Trace written to: {}", output_path.display());
            if strategy.not_applied_count > 0 {
                println!(
                    "The driver did not apply {} of the actions. Use `bombadil trace` to inspect which.",
                    strategy.not_applied_count
                );
            }
            if strategy.violations_count > 0 {
                std::process::exit(2);
            }
            if let ExitReason::Stalled = exit_reason {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Fuzz {
            exit_on_violation,
            time_limit_run,
            time_limit_fuzz,
            swarm,
            parallelism,
            weights,
            output_path,
            output_path_overwrite,
            action_templates,
            driver,
        } => {
            if antithesis::is_in_guest() {
                bail!(
                    "bombadil fuzzing mode is not available in antithesis; use `test`"
                );
            }
            let interrupted = Interrupt::install()?.flag();
            let output_path = resolve_output_path(&output_path)?;
            let (driver, protected) = driver.driver(
                interrupted.clone(),
                Some(time_limit_fuzz),
                &output_path,
                weights.as_ref(),
                action_templates.action_templates_path.as_ref(),
            )?;
            let specification_bundle = driver.specification_bundle.clone();
            let weights = weights
                .as_deref()
                .map(Weights::<ExternalActionTemplate>::load)
                .transpose()?;
            check_output(
                &bombadil_trace::numbered_trace_path(&output_path, 0),
                &protected,
            )?;
            let action_templates = ActionTemplates::create(&action_templates)?;
            println!("Storing traces in {}", output_path.display());
            let result = fuzzer::fuzz(fuzzer::FuzzOptions {
                rng: AntithesisRng,
                driver: Arc::new(driver),
                specification_bundle,
                strategy: quiet_strategy,
                output_writer: ExternalOutputWriter {
                    root_path: output_path.clone(),
                    overwrite: output_path_overwrite,
                    protected,
                },
                templates: action_templates
                    .as_ref()
                    .map(|templates| templates.registry().clone()),
                weights,
                interrupted,
                time_limit_fuzz,
                time_limit_run,
                swarm,
                parallelism,
                exit_on_violation,
            });
            let written =
                action_templates.map_or(Ok(()), ActionTemplates::finish);
            let result = or_logged(result, written)?;
            print!(
                "{}",
                fuzz_report::render(&result, &output_path, "bombadil trace")
            );
            fuzz_report::exit(&result)
        }
        Command::Shrink {
            shrink_options,
            driver,
        } => {
            let options = shrink_options.resolve(load_trace_actions)?;
            let (driver, _) = driver.driver(
                options.interrupted.clone(),
                options.time_limit,
                &options.output_path,
                None,
                None,
            )?;
            let specification_bundle = driver.specification_bundle.clone();
            let result =
                bombadil::shrink::shrink(bombadil::shrink::ShrinkOptions {
                    driver: Arc::new(driver),
                    specification_bundle,
                    strategy: quiet_strategy,
                    trace_writer: |path| {
                        ExternalTraceWriter::initialize(path, false)
                    },
                    trace: options.trace,
                    property_name: options.property_name,
                    output_path: options.output_path.clone(),
                    output_path_overwrite: options.output_path_overwrite,
                    parallelism: options.parallelism,
                    interrupted: options.interrupted,
                    time_limit: options.time_limit,
                    settings: options.settings,
                })?;
            shrink::print_result(&result);
            println!(
                "Shrunk trace written to: {}\n",
                options.output_path.display()
            );
            Ok(())
        }
    }
}

/// The strategy of fuzz and shrink runs, whose actions are chosen for them.
fn quiet_strategy() -> ExternalStrategy<AntithesisRng> {
    ExternalStrategy {
        rng: AntithesisRng,
        mode: ExternalTestMode::RandomWalk,
        test_start: None,
        violations_count: 0,
        not_applied_count: 0,
        exit_on_violation: false,
        deadline: None,
        quiet: true,
    }
}

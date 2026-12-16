use std::{
    collections::BTreeSet,
    fmt::{self, Display, Formatter},
    path::Path,
};

use anyhow::{Result, bail};
use bombadil::{
    driver::RunId,
    fuzzer::{FuzzExitReason, FuzzResult},
    styled,
};

/// The summary printed after a campaign. `inspect_command` is what shows a
/// trace file given as its last argument.
pub fn render<'a>(
    result: &'a FuzzResult,
    output_path: &'a Path,
    inspect_command: &'a str,
) -> impl Display + 'a {
    Report {
        result,
        output_path,
        inspect_command,
    }
}

struct Report<'a> {
    result: &'a FuzzResult,
    output_path: &'a Path,
    inspect_command: &'a str,
}

impl Report<'_> {
    /// Writes a command that takes the trace of the run.
    fn command(
        &self,
        f: &mut Formatter<'_>,
        command: &str,
        run_id: RunId,
    ) -> fmt::Result {
        writeln!(
            f,
            "\n  {}",
            styled::italic(format_args!(
                "{command} {}",
                bombadil_trace::numbered_trace_path(self.output_path, run_id.0)
                    .display()
            ))
        )
    }
}

impl Display for Report<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let result = self.result;
        let run_ids = result.violation_run_ids();
        let runs = match result.runs_count {
            1 => "1 run".to_string(),
            n => format!("{n} runs"),
        };
        let findings = match run_ids.len() {
            0 if !result.run_errors.is_empty()
                || !result.setup_errors.is_empty() =>
            {
                format!(" with errors and no violations reported in {runs}")
            }
            0 => format!(" with no violations in {runs}"),
            n => format!(", finding violations in {n} of {runs}"),
        };
        let heading = styled::bold(match result.exit_reason {
            FuzzExitReason::ExitOnViolation => {
                format!("Fuzzing finished{findings}!")
            }
            FuzzExitReason::TimeLimit => {
                format!("Fuzzing finished after time limit{findings}!")
            }
            FuzzExitReason::Interrupted => {
                format!("Fuzzing was interrupted by SIGINT{findings}!")
            }
            FuzzExitReason::WorkersPanicked => {
                format!("Fuzzing stopped as all workers panicked{findings}!")
            }
            FuzzExitReason::WorkersFailedSetup => {
                format!(
                    "Fuzzing stopped as all workers failed to initialize{findings}!"
                )
            }
        });

        let runs_errored_count = runs_errored_count(result);
        let heading = styled::red(heading).when(
            !run_ids.is_empty()
                || !result.setup_errors.is_empty()
                || !result.worker_panics.is_empty()
                || runs_errored_count > 0,
        );
        writeln!(f, "\n{heading}")?;
        for error in &result.setup_errors {
            writeln!(f, "\nSession initialization failed: {error}")?;
        }
        for panic in &result.worker_panics {
            writeln!(f, "\nA fuzz worker panicked: {panic}")?;
        }

        if let Some(run_id) = result.run_errors.values().flatten().min() {
            match runs_errored_count {
                1 => writeln!(f, "\n1 run errored:\n")?,
                n => writeln!(f, "\n{n} runs errored:\n")?,
            }
            for (error, run_ids) in
                result.run_errors.iter().take(ERRORS_SHOWN_MAX)
            {
                write!(f, "  run")?;
                if run_ids.len() > 1 {
                    write!(f, "s")?;
                }
                for (index, run_id) in
                    run_ids.iter().take(RUN_IDS_SHOWN_MAX).enumerate()
                {
                    let separator = if index == 0 { " " } else { ", " };
                    write!(f, "{separator}{run_id}")?;
                }
                if run_ids.len() > RUN_IDS_SHOWN_MAX {
                    write!(
                        f,
                        " and {} more",
                        run_ids.len() - RUN_IDS_SHOWN_MAX
                    )?;
                }
                writeln!(f, ": {error}")?;
            }
            if result.run_errors.len() > ERRORS_SHOWN_MAX {
                writeln!(
                    f,
                    "  and {} other errors",
                    result.run_errors.len() - ERRORS_SHOWN_MAX
                )?;
            }
            // Inspect doesn't show the error, but it's the last entry of
            // the trace.
            writeln!(f, "\nShow the trace of an errored run using:")?;
            self.command(f, "bombadil trace", *run_id)?;
        }
        if let Some(run_id) = run_ids.first() {
            if run_ids.len() == 1 {
                writeln!(f, "\nInspect the violation using:")?;
            } else {
                writeln!(
                    f,
                    "\nInspect a violation like this (replacing the run ID in the path):"
                )?;
            }
            self.command(f, self.inspect_command, *run_id)?;
        }
        Ok(())
    }
}

fn runs_errored_count(result: &FuzzResult) -> usize {
    result.run_errors.values().map(BTreeSet::len).sum()
}

const ERRORS_SHOWN_MAX: usize = 5;
const RUN_IDS_SHOWN_MAX: usize = 10;

/// Exits with code 2 if the campaign found violations. Errored runs and
/// worker panics are an error only without violations.
pub fn exit(result: &FuzzResult) -> Result<()> {
    if !result.property_violation_run_ids.is_empty() {
        std::process::exit(2);
    }
    if !result.worker_panics.is_empty() {
        bail!("{} fuzz worker(s) panicked", result.worker_panics.len());
    }
    if !result.setup_errors.is_empty() {
        bail!(
            "{} fuzz worker(s) failed to initialize",
            result.setup_errors.len()
        );
    }
    let runs_errored_count = runs_errored_count(result);
    if runs_errored_count > 0 {
        bail!("{runs_errored_count} fuzz run(s) errored");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::generators::{integers, sampled_from, text, vecs};
    use hegel::{Generator, TestCase};
    use std::collections::BTreeMap;

    #[hegel::composite]
    fn results(tc: &TestCase) -> FuzzResult {
        let runs_count = tc.draw(integers::<u64>().max_value(8));
        let mut property_violation_run_ids: BTreeMap<String, BTreeSet<RunId>> =
            BTreeMap::new();
        if runs_count > 0 {
            let run_ids = || {
                vecs(integers::<u64>().max_value(runs_count - 1)).min_size(1)
            };
            for name in tc.draw(vecs(text()).max_size(3)) {
                property_violation_run_ids
                    .entry(name)
                    .or_default()
                    .extend(tc.draw(run_ids()).into_iter().map(RunId));
            }
        }
        let mut run_errors: BTreeMap<String, BTreeSet<RunId>> = BTreeMap::new();
        if runs_count > 0 {
            for error in tc.draw(vecs(text()).max_size(3)) {
                let run_id = tc.draw(integers().max_value(runs_count - 1));
                run_errors.entry(error).or_default().insert(RunId(run_id));
            }
        }
        FuzzResult {
            run_errors,
            setup_errors: tc.draw(vecs(text()).max_size(2)),
            exit_reason: tc.draw_silent(sampled_from(vec![
                FuzzExitReason::TimeLimit,
                FuzzExitReason::Interrupted,
                FuzzExitReason::ExitOnViolation,
                FuzzExitReason::WorkersPanicked,
                FuzzExitReason::WorkersFailedSetup,
            ])),
            runs_count,
            property_violation_run_ids,
            worker_panics: tc.draw(vecs(text()).max_size(2)),
        }
    }

    #[hegel::test]
    fn trace_command_names_an_errored_run(tc: TestCase) {
        let result = tc.draw(results().print_as_debug());
        let rendered =
            render(&result, Path::new("out/run.bin"), "inspect").to_string();
        for error in result.run_errors.keys() {
            assert!(rendered.contains(error));
        }
        let commands: Vec<&str> = rendered
            .split("bombadil trace out/run-")
            .skip(1)
            .map(|rest| rest.split(".bin").next().unwrap())
            .collect();
        if result.run_errors.is_empty() {
            assert!(commands.is_empty());
            return;
        }
        let [command] = commands[..] else {
            panic!("expected one command in {rendered:?}");
        };
        let run_id = RunId(command.parse().unwrap());
        assert!(result.run_errors.values().any(|ids| ids.contains(&run_id)));
    }

    #[hegel::test]
    fn inspect_command_names_a_violating_run(tc: TestCase) {
        let result = tc.draw(results().print_as_debug());
        let rendered =
            render(&result, Path::new("out/run.bin"), "inspect").to_string();
        let commands: Vec<&str> = rendered
            .split("inspect out/run-")
            .skip(1)
            .map(|rest| rest.split(".bin").next().unwrap())
            .collect();
        for message in result.worker_panics.iter().chain(&result.setup_errors) {
            assert!(rendered.contains(message));
        }

        let run_ids = result.violation_run_ids();
        if run_ids.is_empty() {
            assert!(commands.is_empty());
            assert!(rendered.contains("no violations"));
            return;
        }
        let [command] = commands[..] else {
            panic!("expected one command in {rendered:?}");
        };
        let run_id: u64 = command.parse().unwrap();
        assert!(run_ids.contains(&RunId(run_id)));
        assert_eq!(
            rendered.contains("replacing the run ID"),
            run_ids.len() > 1
        );
        assert!(rendered.contains(&format!(
            "violations in {} of {}",
            run_ids.len(),
            result.runs_count
        )));
    }
}

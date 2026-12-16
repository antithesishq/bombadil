//! External drivers: Bombadil drives an app through a separate driver
//! program (for example a SwiftUI, Jetpack Compose or Flutter test
//! harness) that speaks the line-delimited JSON protocol in
//! [`protocol`] over its stdin and stdout.

use std::io::Write;
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow, bail};
use bombadil::driver::RunState;
use bombadil::model::Picked;
use bombadil::render::Formatted;
use bombadil::replay::Replay;
use bombadil::runner::{ControlFlow, PropertiesState, RunStrategy};
use bombadil::specification::convert::ToSchema;
use bombadil::specification::domain::Snapshot;
use bombadil::styled;
use bombadil::tree::Leaves;
use bombadil_schema::Time;
use rand::{RngExt, TryRng};

use crate::action::{ExternalAction, ExternalActionTemplate};
use crate::driver::{ExternalSession, ExternalState};

pub mod action;
pub mod driver;
pub mod protocol;
pub mod trace;

pub enum ExternalTestMode {
    RandomWalk,
    Reproduce(Replay<ExternalAction>),
}

pub enum ExitReason {
    ExitOnViolation,
    TimeLimit,
    Stalled,
    Interrupted,
    Reproduced,
    AllDefinite,
}

pub struct ExternalStrategy<Rng: TryRng> {
    pub rng: Rng,
    pub mode: ExternalTestMode,
    pub test_start: Option<Time>,
    pub violations_count: u64,
    /// Actions the driver said it did not apply.
    pub not_applied_count: u64,
    pub exit_on_violation: bool,
    pub deadline: Option<SystemTime>,
    pub quiet: bool,
}

impl<Rng: TryRng + RngExt> ExternalStrategy<Rng> {
    fn pick_action(
        &mut self,
        leaves: &Leaves<'_, ExternalActionTemplate>,
        now: Time,
    ) -> Result<Picked<ExternalAction>> {
        if leaves.as_slice().is_empty() {
            bail!("no actions available");
        }
        match &mut self.mode {
            ExternalTestMode::RandomWalk => {
                Ok(Picked::generate(leaves.pick(&mut self.rng)?, &mut self.rng))
            }
            ExternalTestMode::Reproduce(replay) => replay
                .next(leaves, now)
                .map_err(|e| {
                    anyhow!(
                        "{e} action {} not produced by the spec",
                        e.original.action.0
                    )
                })?
                .ok_or_else(|| {
                    anyhow!("no remaining actions in reproduce queue")
                }),
        }
    }
}

impl<Rng: TryRng + RngExt> RunStrategy<ExternalSession>
    for ExternalStrategy<Rng>
{
    type StopValue = ExitReason;

    fn on_new_state(
        &mut self,
        state: &ExternalState,
        _last_action: Option<&ExternalAction>,
        _snapshots: &[Snapshot],
        properties: PropertiesState<'_>,
    ) -> Result<ControlFlow<ExitReason, ()>> {
        let test_start = *self.test_start.get_or_insert(state.timestamp());

        self.violations_count += properties.violations.len() as u64;
        self.not_applied_count += u64::from(state.not_applied.is_some());
        if !self.quiet {
            for violation in properties.violations {
                log::info!("violation of property `{}`", violation.name);
                let markup = bombadil_schema::markup::render_violation(
                    &violation.to_schema(),
                );
                println!(
                    "\n{}\n\n{}\n",
                    styled::red(styled::bold(format_args!(
                        "{} was violated:",
                        violation.name
                    ))),
                    styled::markup_to_styled(&markup, test_start)
                );
            }
        }

        if self.violations_count > 0 && self.exit_on_violation {
            return Ok(ControlFlow::Stop(ExitReason::ExitOnViolation));
        }
        if properties.all_definite {
            log::info!("all properties are definite, stopping");
            return Ok(ControlFlow::Stop(ExitReason::AllDefinite));
        }
        if let ExternalTestMode::Reproduce(remaining) = &self.mode
            && remaining.is_empty()
        {
            return Ok(ControlFlow::Stop(ExitReason::Reproduced));
        }
        if self
            .deadline
            .is_some_and(|deadline| SystemTime::now() >= deadline)
        {
            return Ok(ControlFlow::Stop(ExitReason::TimeLimit));
        }
        Ok(ControlFlow::Continue(()))
    }

    fn pick(
        &mut self,
        state: &ExternalState,
        leaves: &Leaves<'_, ExternalActionTemplate>,
    ) -> Result<ControlFlow<ExitReason, Picked<ExternalAction>>> {
        let picked = self.pick_action(leaves, state.timestamp())?;
        if !self.quiet {
            let test_start = *self.test_start.get_or_insert(state.timestamp());
            let elapsed = Duration::from_micros(
                state
                    .timestamp()
                    .as_micros()
                    .saturating_sub(test_start.as_micros()),
            );
            println!("{} {}", Formatted(&elapsed), Formatted(&picked.action));
            std::io::stdout().flush()?;
        }
        Ok(ControlFlow::Continue(picked))
    }

    fn deadline(&self) -> Option<Time> {
        self.deadline.map(Time::from_system_time)
    }

    fn on_time_limit(&mut self) -> Result<ExitReason> {
        if self.test_start.is_none() {
            bail!("time limit reached before evaluating any state");
        }
        Ok(ExitReason::TimeLimit)
    }

    fn on_stalled(&mut self) -> Result<ExitReason> {
        Ok(ExitReason::Stalled)
    }

    fn on_interrupted(&mut self) -> Result<ExitReason> {
        if self.test_start.is_none() {
            bail!("interrupted before evaluating any state");
        }
        Ok(ExitReason::Interrupted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bombadil::model::action_key;
    use bombadil::replay::Recorded;
    use bombadil::specification::generators::StringGenerator;
    use bombadil::tree::Tree;
    use rand::{SeedableRng, rngs::StdRng};
    use serde_json::json;

    /// The recorded key wins over an earlier template that also accepts
    /// the action.
    #[test]
    fn reproduced_action_keeps_its_recorded_template() {
        let text = ExternalActionTemplate::String(StringGenerator::Text {
            length: 1..=100,
        });
        let email = ExternalActionTemplate::String(StringGenerator::Email);
        let picked = Picked {
            action: ExternalAction(json!("tom@example.com")),
            template: action_key(&email),
        };
        let tree = Tree::Branch {
            branches: vec![
                (1, Tree::Leaf { value: text }),
                (1, Tree::Leaf { value: email }),
            ],
        };
        let recorded = Recorded {
            action: picked.action.clone(),
            template: Some(picked.template),
            waited: None,
        };
        let mut strategy = ExternalStrategy {
            rng: StdRng::seed_from_u64(0),
            mode: ExternalTestMode::Reproduce(Replay::new([recorded])),
            test_start: None,
            violations_count: 0,
            not_applied_count: 0,
            exit_on_violation: false,
            deadline: None,
            quiet: true,
        };
        assert_eq!(
            strategy
                .pick_action(&tree.leaves(), Time::from_micros(0))
                .unwrap(),
            picked
        );
    }
}

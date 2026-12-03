use std::time::SystemTime;

use anyhow::{Result, bail};
use bombadil::driver::RunState;
use bombadil::model::{Picked, accepting_key};
use bombadil::render::Formatted;
use bombadil::runner::{ControlFlow, PropertiesState, RunStrategy};
use bombadil::specification::domain::Snapshot;
use bombadil::styled;
use bombadil::tree::{Leaves, Tree};
use bombadil_browser::browser::actions::{
    BrowserAction, BrowserActionTemplate,
};
use bombadil_browser::convert::ToSchema;
use bombadil_browser::match_pattern::MatchPattern;
use bombadil_browser::url::parse_browser_url;
use bombadil_schema::browser::Fingerprint;
use bombadil_schema::markup;
use rand::{RngExt, TryRng};
use url::Url;

pub use bombadil_browser::strategy::{ExitReason, TestMode, TestResult};

use crate::driver::BidiSession;
use crate::state::BidiState;

/// The browser driver's test strategy, for BiDi sessions.
pub struct TestStrategy<Rng> {
    pub rng: Rng,
    pub mode: TestMode,
    pub exit_on_violation: bool,
    pub test_start: Option<bombadil_schema::Time>,
    pub deadline: Option<SystemTime>,
    pub allow_urls: Vec<MatchPattern>,
    pub violations_count: u64,
    pub quiet: bool,
}

impl<Rng: TryRng + RngExt> TestStrategy<Rng> {
    fn is_url_allowed(&self, url: &Url) -> bool {
        self.allow_urls.iter().any(|pattern| pattern.matches(url))
    }

    fn stop(&self, exit_reason: ExitReason) -> TestResult {
        TestResult {
            exit_reason,
            violations_count: self.violations_count,
        }
    }

    fn pick_action(
        &mut self,
        leaves: &Leaves<'_, BrowserActionTemplate>,
    ) -> Result<Picked<BrowserAction>> {
        if leaves.as_slice().is_empty() {
            bail!("no actions available");
        }
        match &mut self.mode {
            TestMode::RandomWalk => {
                Ok(Picked::generate(leaves.pick(&mut self.rng)?, &mut self.rng))
            }
            TestMode::Reproduce(actions_original) => {
                let Some(original) = actions_original.pop_front() else {
                    bail!(
                        "no remaining actions in prefix to apply (this is a bug)"
                    )
                };
                let Some(template) = accepting_key(leaves, &original) else {
                    println!(
                        "\n{}\n\n{}\n\n{}\n\n{}\n",
                        styled::maybe_red(styled::maybe_bold(
                            "no match for original:".into()
                        )),
                        Formatted(&original.action),
                        styled::maybe_red(styled::maybe_bold(
                            "in the set of available actions:".into()
                        )),
                        leaves
                            .as_slice()
                            .iter()
                            .map(|(action, _)| format!(
                                "{}",
                                Formatted(*action)
                            ))
                            .collect::<Vec<String>>()
                            .join("\n")
                    );
                    bail!("reproduction and original test diverged!");
                };
                Ok(Picked {
                    action: original.action,
                    template,
                })
            }
        }
    }
}

impl<Rng: TryRng + RngExt> RunStrategy<BidiSession> for TestStrategy<Rng> {
    type StopValue = TestResult;

    fn on_new_state(
        &mut self,
        state: &BidiState,
        leaves: &Leaves<'_, BrowserActionTemplate>,
        _last_action: Option<&BrowserAction>,
        _snapshots: &[Snapshot],
        properties: PropertiesState<'_>,
    ) -> Result<ControlFlow<Self::StopValue, Picked<BrowserAction>>> {
        let test_start = *self.test_start.get_or_insert(
            bombadil_schema::Time::from_system_time(state.timestamp),
        );

        self.violations_count += properties.violations.len() as u64;
        if !self.quiet {
            for violation in properties.violations {
                log::info!("violation of property `{}`", violation.name);
                let markup = markup::render_violation(&violation.to_schema());
                println!(
                    "\n{}\n\n{}\n",
                    styled::maybe_red(styled::maybe_bold(format!(
                        "{} was violated:",
                        violation.name
                    ))),
                    styled::markup_to_styled(&markup, test_start)
                );
            }
        }

        if self.violations_count > 0 && self.exit_on_violation {
            return Ok(ControlFlow::Stop(
                self.stop(ExitReason::ExitOnViolation),
            ));
        }
        if properties.all_definite {
            log::info!("all properties are definite, stopping");
            return Ok(ControlFlow::Stop(self.stop(ExitReason::AllDefinite)));
        }
        if let TestMode::Reproduce(actions) = &self.mode
            && actions.is_empty()
        {
            return Ok(ControlFlow::Stop(self.stop(ExitReason::Reproduced)));
        }
        if let Some(deadline) = self.deadline()
            && state.timestamp() >= deadline
        {
            log::info!("time limit reached, stopping");
            return Ok(ControlFlow::Stop(self.stop(ExitReason::TimeLimit)));
        }

        let picked = self.pick_action(leaves)?;
        if !self.quiet {
            let elapsed = std::time::Duration::from_micros(
                state
                    .timestamp()
                    .as_micros()
                    .saturating_sub(test_start.as_micros()),
            );
            println!("{} {}", Formatted(&elapsed), Formatted(&picked.action));
        }
        Ok(ControlFlow::Continue(picked))
    }

    fn deadline(&self) -> Option<bombadil_schema::Time> {
        self.deadline.map(bombadil_schema::Time::from_system_time)
    }

    fn on_time_limit(&mut self) -> Result<Self::StopValue> {
        Ok(self.stop(ExitReason::TimeLimit))
    }

    fn on_stalled(&mut self) -> Result<Self::StopValue> {
        Ok(self.stop(ExitReason::Stalled))
    }

    fn on_interrupted(&mut self) -> Result<Self::StopValue> {
        Ok(self.stop(ExitReason::Interrupted))
    }

    fn constrain(
        &self,
        state: &BidiState,
        tree: Tree<BrowserActionTemplate>,
    ) -> Tree<BrowserActionTemplate> {
        if !self.is_url_allowed(&state.url) {
            // At a disallowed URL the only way is back.
            return tree
                .filter(&|action| matches!(action, BrowserAction::Back));
        }
        // Drop clicks that would take us to a disallowed URL.
        tree.filter(&|action| match action {
            BrowserAction::Click {
                fingerprint:
                    Fingerprint {
                        href: Some(href), ..
                    },
                ..
            }
            | BrowserAction::DoubleClick {
                fingerprint:
                    Fingerprint {
                        href: Some(href), ..
                    },
                ..
            } => parse_browser_url(href, &state.url)
                .map(|url| self.is_url_allowed(&url))
                .unwrap_or(true),
            _ => true,
        })
    }
}

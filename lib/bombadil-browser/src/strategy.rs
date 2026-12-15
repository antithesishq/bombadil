use crate::browser::actions::BrowserActionTemplate;
use crate::match_pattern::MatchPattern;
use crate::url::parse_browser_url;
use anyhow::{Result, bail};
use bombadil::driver::{InterfaceSession, RunState};
use bombadil::model::Picked;
use bombadil::render::Formatted;
use bombadil::replay::Replay;
use bombadil::runner::PropertiesState;
use bombadil::runner::{ControlFlow, RunStrategy};
use bombadil::styled;
use bombadil::{
    specification::domain::Snapshot,
    tree::{Leaves, Tree},
};
use bombadil_schema::browser::Fingerprint;
use rand::{RngExt, TryRng};
use std::time::SystemTime;
use url::Url;

use crate::{
    browser::{actions::BrowserAction, state::CapturedState},
    convert::ToSchema,
};
use bombadil_schema::markup;

pub enum TestMode {
    RandomWalk,
    Reproduce(Replay<BrowserAction>),
}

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

#[derive(Clone, Copy, Debug)]
pub enum ExitReason {
    ExitOnViolation,
    TimeLimit,
    Stalled,
    Interrupted,
    Reproduced,
    AllDefinite,
}

#[derive(Clone, Copy, Debug)]
pub struct TestResult {
    pub exit_reason: ExitReason,
    pub violations_count: u64,
}

impl<Rng: TryRng + RngExt> TestStrategy<Rng> {
    fn is_url_allowed(&self, url: &Url) -> bool {
        self.allow_urls.iter().any(|pattern| pattern.matches(url))
    }

    fn exclude_disallowed_urls(
        &self,
        current_url: &Url,
        tree: Tree<BrowserActionTemplate>,
    ) -> Tree<BrowserActionTemplate> {
        if self.is_url_allowed(current_url) {
            // Preemptively drop clicks that'd take us to a disallowed URL.
            tree.filter(&|a| match a {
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
                } => parse_browser_url(href, current_url)
                    .map(|url| self.is_url_allowed(&url))
                    .unwrap_or(true),
                _ => true,
            })
        } else {
            // If we've already ended up at a disallowed URL, we force a
            // backwards navigation if possible.
            tree.filter(&|a| matches!(a, BrowserAction::Back))
        }
    }

    /// The next action, or `None` when a reproduction has finished.
    fn pick_action(
        &mut self,
        leaves: &Leaves<'_, BrowserActionTemplate>,
        now: bombadil_schema::Time,
    ) -> Result<Option<Picked<BrowserAction>>> {
        let replay = match &mut self.mode {
            TestMode::RandomWalk => {
                if leaves.as_slice().is_empty() {
                    bail!("no actions available");
                }
                return Ok(Some(Picked::generate(
                    leaves.pick(&mut self.rng)?,
                    &mut self.rng,
                )));
            }
            TestMode::Reproduce(replay) => replay,
        };
        let diverged = match replay.next(leaves, now) {
            Ok(picked) => return Ok(picked),
            Err(diverged) => diverged,
        };
        println!(
            "\n{}\n\n{}\n\n{}\n\n{}\n",
            styled::red(styled::bold("no match for original:")),
            Formatted(&diverged.original.action),
            styled::red(styled::bold("in the set of available actions:")),
            leaves
                .as_slice()
                .iter()
                .map(|(action, _)| format!("{}", Formatted(*action)))
                .collect::<Vec<String>>()
                .join("\n")
        );
        bail!("{diverged}");
    }
}

impl<S, Rng> RunStrategy<S> for TestStrategy<Rng>
where
    S: InterfaceSession<
            Action = BrowserAction,
            ActionTemplate = BrowserActionTemplate,
        >,
    S::State: AsRef<CapturedState>,
    Rng: TryRng + RngExt,
{
    type StopValue = TestResult;

    fn on_new_state(
        &mut self,
        state: &S::State,
        _last_action: Option<&BrowserAction>,
        _snapshots: &[Snapshot],
        properties: PropertiesState<'_>,
    ) -> anyhow::Result<ControlFlow<Self::StopValue, ()>> {
        let test_start = *self.test_start.get_or_insert(state.timestamp());

        self.violations_count += properties.violations.len() as u64;
        if !self.quiet {
            for violation in properties.violations {
                log::info!("violation of property `{}`", violation.name);
                let api_violation = violation.to_schema();
                let markup = markup::render_violation(&api_violation);
                let text = styled::markup_to_styled(&markup, test_start);
                println!(
                    "\n{}\n\n{}\n",
                    styled::red(styled::bold(format_args!(
                        "{} was violated:",
                        violation.name
                    ))),
                    text
                );
            }
        }

        if self.violations_count > 0 && self.exit_on_violation {
            return Ok(ControlFlow::Stop(TestResult {
                exit_reason: ExitReason::ExitOnViolation,
                violations_count: self.violations_count,
            }));
        }

        if properties.all_definite {
            log::info!("all properties are definite, stopping");
            return Ok(ControlFlow::Stop(TestResult {
                exit_reason: ExitReason::AllDefinite,
                violations_count: self.violations_count,
            }));
        }

        if let Some(deadline) =
            self.deadline.map(bombadil_schema::Time::from_system_time)
            && state.timestamp() >= deadline
        {
            log::info!("time limit reached, stopping");
            return Ok(ControlFlow::Stop(TestResult {
                exit_reason: ExitReason::TimeLimit,
                violations_count: self.violations_count,
            }));
        }

        Ok(ControlFlow::Continue(()))
    }

    fn pick(
        &mut self,
        state: &S::State,
        leaves: &Leaves<'_, BrowserActionTemplate>,
    ) -> anyhow::Result<ControlFlow<Self::StopValue, Picked<BrowserAction>>>
    {
        let Some(picked) = self.pick_action(leaves, state.timestamp())? else {
            return Ok(ControlFlow::Stop(TestResult {
                exit_reason: ExitReason::Reproduced,
                violations_count: self.violations_count,
            }));
        };
        if !self.quiet {
            let test_start = *self.test_start.get_or_insert(state.timestamp());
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

    fn on_time_limit(&mut self) -> anyhow::Result<Self::StopValue> {
        Ok(TestResult {
            exit_reason: ExitReason::TimeLimit,
            violations_count: self.violations_count,
        })
    }

    fn on_stalled(&mut self) -> anyhow::Result<Self::StopValue> {
        Ok(TestResult {
            exit_reason: ExitReason::Stalled,
            violations_count: self.violations_count,
        })
    }

    fn constrain(
        &self,
        state: &S::State,
        tree: Tree<BrowserActionTemplate>,
    ) -> Tree<BrowserActionTemplate> {
        self.exclude_disallowed_urls(&state.as_ref().url, tree)
    }

    fn on_interrupted(&mut self) -> anyhow::Result<Self::StopValue> {
        Ok(TestResult {
            exit_reason: ExitReason::Interrupted,
            violations_count: self.violations_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bombadil::model::action_key;
    use bombadil::replay::Recorded;
    use bombadil::specification::generators::StringGenerator;
    use bombadil_schema::Time;
    use rand::{SeedableRng, rngs::StdRng};

    /// The recorded key wins over an earlier template that also accepts
    /// the action.
    #[test]
    fn reproduced_action_keeps_its_recorded_template() {
        let text: BrowserActionTemplate = BrowserAction::TypeText {
            text: StringGenerator::Text { length: 1..=100 },
        };
        let email: BrowserActionTemplate = BrowserAction::TypeText {
            text: StringGenerator::Email,
        };
        let picked = Picked {
            action: BrowserAction::TypeText {
                text: "tom@example.com".to_string(),
            },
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
        let mut strategy = TestStrategy {
            rng: StdRng::seed_from_u64(0),
            mode: TestMode::Reproduce(Replay::new([recorded])),
            exit_on_violation: false,
            test_start: None,
            deadline: None,
            allow_urls: vec![],
            violations_count: 0,
            quiet: true,
        };
        assert_eq!(
            strategy
                .pick_action(&tree.leaves(), Time::from_micros(0))
                .unwrap(),
            Some(picked)
        );
    }
}

//! Replaying the actions recorded in a trace.

use std::collections::VecDeque;
use std::time::Duration;

use bombadil_schema::{ActionKey, Time};

use crate::driver::ActionTemplate;
use crate::model::{Picked, action_key};
use crate::render::Formatted;
use crate::tree::Leaves;

/// An action read back from a trace, for replay.
#[derive(Clone, Debug, PartialEq)]
pub struct Recorded<A> {
    pub action: A,
    /// The trace's `action_taken`: the key of the template the action
    /// was credited to. `None` for traces that don't record it.
    pub template: Option<ActionKey>,
    /// How long a wait took.
    pub waited: Option<Duration>,
}

impl<A> Recorded<A> {
    pub fn map<B>(self, f: impl FnOnce(A) -> B) -> Recorded<B> {
        Recorded {
            action: f(self.action),
            template: self.template,
            waited: self.waited,
        }
    }
}

/// Key of the template to credit for a replayed action, or `None` if no
/// available template accepts it.
///
/// The recorded key wins if a template with that key accepts the action.
/// Otherwise the first accepting template is credited, which is a guess
/// when several accept: the action alone can't tell them apart. That
/// happens when the trace has no key, or no accepting template has it: a
/// shrunk sequence, a changed spec, or a click on an element whose
/// fingerprint changed (the key hashes the whole fingerprint, accepting
/// matches it loosely).
pub fn accepting_key<A, T: ActionTemplate<A>>(
    actions_available: &Leaves<'_, T>,
    recorded: &Recorded<A>,
) -> Option<ActionKey> {
    let templates = || {
        actions_available
            .as_slice()
            .iter()
            .map(|(template, _)| *template)
    };
    if let Some(key) = recorded.template
        && templates().any(|template| {
            action_key(template) == key && template.accepts(&recorded.action)
        })
    {
        return Some(key);
    }
    templates()
        .find(|template| template.accepts(&recorded.action))
        .map(action_key)
}

/// How many times longer than the original a replay waits for the next
/// action.
const WAIT_DURATION_FACTOR_MAX: f64 = 1.5;

/// Key of the template to keep waiting with, after `waits` waits that took
/// `waited`: for about as long as the original did, or longer unless `next`
/// is available.
pub fn waiting_key<A, T: ActionTemplate<A>>(
    actions_available: &Leaves<'_, T>,
    wait: &Recorded<A>,
    waited_original: Duration,
    next: Option<&Recorded<A>>,
    waited: Duration,
    waits: u32,
) -> Option<ActionKey> {
    let next_available = next
        .is_some_and(|next| accepting_key(actions_available, next).is_some());
    let waited_max = if next_available {
        // A wait takes a whole step, so stop where another one would end
        // further from the original duration.
        let wait_half = waited.checked_div(2 * waits).unwrap_or_default();
        waited_original.saturating_sub(wait_half)
    } else {
        waited_original.mul_f64(WAIT_DURATION_FACTOR_MAX)
    };
    if waited < waited_max {
        accepting_key(actions_available, wait)
    } else {
        None
    }
}

/// Recorded actions being replayed in order, with consecutive waits as one,
/// since how many states a wait takes varies between runs.
#[derive(Debug)]
pub struct Replay<A> {
    actions: VecDeque<Recorded<A>>,
    /// When the wait at the front started, and how many waits it has
    /// taken so far.
    waiting: Option<(Time, u32)>,
}

/// No available template accepts `original`.
#[derive(Debug, PartialEq)]
pub struct Diverged<A> {
    pub original: Recorded<A>,
    /// How long the replay and the original waited before it.
    pub waited: Option<(Duration, Duration)>,
}

impl<A> std::fmt::Display for Diverged<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reproduction and original test diverged")?;
        if let Some((waited, waited_original)) = self.waited {
            write!(
                f,
                " after waiting {} (originally {})",
                Formatted(&waited),
                Formatted(&waited_original)
            )?;
        }
        write!(f, "!")
    }
}

impl<A> Replay<A> {
    pub fn new(recorded: impl IntoIterator<Item = Recorded<A>>) -> Self {
        let mut actions: VecDeque<Recorded<A>> = VecDeque::new();
        for recorded in recorded {
            match (
                actions.back_mut().and_then(|last| last.waited.as_mut()),
                recorded.waited,
            ) {
                (Some(waited), Some(more)) => *waited += more,
                _ => actions.push_back(recorded),
            }
        }
        Replay {
            actions,
            waiting: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    /// The action to apply at `now`, or `None` when none remain.
    pub fn next<T: ActionTemplate<A>>(
        &mut self,
        actions_available: &Leaves<'_, T>,
        now: Time,
    ) -> Result<Option<Picked<A>>, Diverged<A>>
    where
        A: Clone,
    {
        let mut waited_before = None;
        if let Some(wait) = self.actions.front()
            && let Some(waited_original) = wait.waited
        {
            let (since, waits) = self.waiting.get_or_insert((now, 0));
            let waited = now.duration_since(*since).unwrap_or_default();
            if let Some(template) = waiting_key(
                actions_available,
                wait,
                waited_original,
                self.actions.get(1),
                waited,
                *waits,
            ) {
                *waits += 1;
                return Ok(Some(Picked {
                    action: wait.action.clone(),
                    template,
                }));
            }
            self.actions.pop_front();
            self.waiting = None;
            waited_before = Some((waited, waited_original));
        }
        let Some(original) = self.actions.pop_front() else {
            return Ok(None);
        };
        match accepting_key(actions_available, &original) {
            Some(template) => Ok(Some(Picked {
                action: original.action,
                template,
            })),
            None => Err(Diverged {
                original,
                waited: waited_before,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Replays a recorded wait against a simulated page that shows a spinner
    //! until it has loaded.

    use std::{
        hash::Hasher,
        io::Write,
        sync::{Arc, OnceLock, atomic::AtomicBool},
        time::{Duration, SystemTime},
    };

    use anyhow::Result;
    use bombadil_schema::Time;
    use hegel::{
        TestCase,
        generators::{booleans, integers},
    };
    use serde::{Deserialize, Serialize};
    use serde_json as json;
    use tempfile::NamedTempFile;

    use crate::{
        driver::{
            ActionTemplate, DriverEvent, FromGeneratedAction, InterfaceSession,
            NoopTraceWriter, RunState,
        },
        model::{Picked, action_key},
        render::Format,
        replay::{Diverged, Recorded, Replay},
        runner::{self, ControlFlow, PropertiesState, RunStrategy},
        specification::{
            bundler::bundle, domain::Snapshot, verifier::Verifier,
        },
        tree::{Leaves, Tree},
    };

    /// Also its own template.
    #[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
    enum Action {
        Wait,
        Act,
    }

    impl Format for Action {
        fn format(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "{self:?}")
        }
    }

    impl ActionTemplate<Action> for Action {
        fn generate<Rng: rand::TryRng + rand::RngExt>(
            &self,
            _: &mut Rng,
        ) -> Action {
            *self
        }

        fn accepts(&self, original: &Action) -> bool {
            self == original
        }

        fn category_hash<H: Hasher>(&self, hasher: &mut H) {
            hasher.write_u8(*self as u8);
        }

        fn contains(&self, other: &Self) -> bool {
            self == other
        }
    }

    impl FromGeneratedAction for Action {
        fn from_generated(value: json::Value) -> Result<Self> {
            Ok(json::from_value(value)?)
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct Page {
        loads_at: Duration,
        /// Whether `Act` is offered while the spinner shows.
        eager: bool,
    }

    impl Page {
        fn offers(self, action: Action, time: Duration) -> bool {
            match action {
                Action::Wait => time < self.loads_at,
                Action::Act => self.eager || time >= self.loads_at,
            }
        }
    }

    /// The time since the session started.
    #[derive(Debug)]
    struct State(Duration);

    impl RunState for State {
        fn timestamp(&self) -> Time {
            Time::from_micros(self.0.as_micros() as u64)
        }
    }

    struct Session {
        tc: TestCase,
        time: Duration,
        pending: bool,
        applied: Vec<(Duration, Action)>,
    }

    impl InterfaceSession for Session {
        type Action = Action;
        type ActionTemplate = Action;
        type State = State;

        fn stall_timeout(&self) -> Duration {
            Duration::from_secs(1)
        }

        fn terminate(&mut self) -> Result<()> {
            Ok(())
        }

        fn next_event(&mut self, _: Duration) -> Option<DriverEvent<State>> {
            if self.pending {
                self.pending = false;
                Some(DriverEvent::StateChanged(Arc::new(State(self.time))))
            } else {
                Some(DriverEvent::Timeout)
            }
        }

        fn apply(&mut self, action: Action, state: Arc<State>) -> Result<()> {
            self.applied.push((state.0, action));
            self.time += Duration::from_millis(
                self.tc.draw(integers::<u64>().min_value(1).max_value(300)),
            );
            self.pending = true;
            Ok(())
        }

        fn extract_snapshots(
            &mut self,
            _: Arc<State>,
            _: Option<&Action>,
        ) -> Result<Vec<Snapshot>> {
            Ok(vec![])
        }

        fn state_timestamp(state: &State) -> SystemTime {
            SystemTime::UNIX_EPOCH + state.0
        }
    }

    struct Strategy {
        page: Page,
        replay: Replay<Action>,
    }

    impl RunStrategy<Session> for Strategy {
        type StopValue = Option<Diverged<Action>>;

        fn on_new_state(
            &mut self,
            _: &State,
            _: Option<&Action>,
            _: &[Snapshot],
            _: PropertiesState,
        ) -> Result<ControlFlow<Self::StopValue, ()>> {
            Ok(ControlFlow::Continue(()))
        }

        fn pick(
            &mut self,
            state: &State,
            leaves: &Leaves<'_, Action>,
        ) -> Result<ControlFlow<Self::StopValue, Picked<Action>>> {
            Ok(match self.replay.next(leaves, state.timestamp()) {
                Ok(Some(picked)) => ControlFlow::Continue(picked),
                Ok(None) => ControlFlow::Stop(None),
                Err(diverged) => ControlFlow::Stop(Some(diverged)),
            })
        }

        fn deadline(&self) -> Option<Time> {
            None
        }

        fn on_time_limit(&mut self) -> Result<Self::StopValue> {
            unreachable!()
        }

        fn on_stalled(&mut self) -> Result<Self::StopValue> {
            unreachable!()
        }

        fn on_interrupted(&mut self) -> Result<Self::StopValue> {
            unreachable!()
        }

        fn constrain(&self, state: &State, tree: Tree<Action>) -> Tree<Action> {
            tree.filter(&|action| self.page.offers(*action, state.0))
        }
    }

    fn bundle_code() -> &'static str {
        static BUNDLE_CODE: OnceLock<String> = OnceLock::new();
        BUNDLE_CODE.get_or_init(|| {
            let specification = r#"
            import { actions } from "@antithesishq/bombadil";
            export const _actions = actions(() => ["Wait", "Act"]);
            "#;
            let mut file = NamedTempFile::with_suffix(".ts").unwrap();
            file.write_all(specification.as_bytes()).unwrap();
            bundle(".", &file.path().display().to_string()).unwrap()
        })
    }

    #[hegel::test]
    fn replays_a_wait_for_as_long_as_the_original(tc: TestCase) {
        let millis = |max| {
            Duration::from_millis(tc.draw(integers::<u64>().max_value(max)))
        };
        let waited_original = millis(1000);
        let page = Page {
            loads_at: millis(2000),
            eager: tc.draw(booleans()),
        };
        let act_follows = tc.draw(booleans());

        let recorded = |action, waited| Recorded {
            action,
            template: Some(action_key(&action)),
            waited,
        };
        let mut actions = vec![recorded(Action::Wait, Some(waited_original))];
        if act_follows {
            actions.push(recorded(Action::Act, None));
        }
        let mut session = Session {
            tc: tc.clone(),
            time: Duration::ZERO,
            pending: true,
            applied: Vec::new(),
        };
        let mut strategy = Strategy {
            page,
            replay: Replay::new(actions),
        };
        let diverged = runner::run(
            &mut session,
            &mut strategy,
            Verifier::new(bundle_code()).unwrap(),
            &mut NoopTraceWriter,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let waits = session
            .applied
            .iter()
            .take_while(|(_, action)| *action == Action::Wait)
            .count();
        let (waits, rest) = session.applied.split_at(waits);
        // When the replay stopped waiting.
        let waited = if act_follows && diverged.is_none() {
            assert_eq!(rest.len(), 1);
            assert_eq!(rest[0].1, Action::Act);
            rest[0].0
        } else {
            assert_eq!(rest, []);
            session.time
        };

        let act_awaited = act_follows && !page.eager;
        // With `Act` available, the replay stops where another wait as
        // long as those so far would end further from the original.
        let waited_max = |waited: Duration, waits: usize| {
            if act_follows && page.eager {
                let wait_half =
                    waited.checked_div(2 * waits as u32).unwrap_or_default();
                waited_original.saturating_sub(wait_half)
            } else {
                waited_original.mul_f64(1.5)
            }
        };
        for (index, (time, _)) in waits.iter().enumerate() {
            assert!(*time < page.loads_at && *time < waited_max(*time, index));
        }
        let waited_max = waited_max(waited, waits.len());
        if act_awaited {
            assert_eq!(diverged.is_some(), waited < page.loads_at);
        } else {
            assert_eq!(diverged, None);
        }
        match diverged {
            Some(diverged) => {
                assert!(waited >= waited_max);
                assert_eq!(diverged.original.action, Action::Act);
                assert_eq!(diverged.waited, Some((waited, waited_original)));
            }
            None => assert!(waited >= waited_max.min(page.loads_at)),
        }
    }

    #[test]
    fn replays_a_wait_slightly_shorter_than_the_original_once() {
        let recorded = |action, waited| Recorded {
            action,
            template: None,
            waited,
        };
        let mut replay = Replay::new([
            recorded(Action::Wait, Some(Duration::from_millis(62))),
            recorded(Action::Act, None),
        ]);
        let tree = Tree::Branch {
            branches: vec![
                (
                    1,
                    Tree::Leaf {
                        value: Action::Wait,
                    },
                ),
                (1, Tree::Leaf { value: Action::Act }),
            ],
        };
        let leaves = tree.leaves();
        // A state every 59 milliseconds.
        let picked: Vec<_> = (0..)
            .map_while(|step| {
                replay
                    .next(&leaves, Time::from_micros(step * 59_000))
                    .unwrap()
            })
            .map(|picked| picked.action)
            .collect();
        assert_eq!(picked, [Action::Wait, Action::Act]);
    }

    #[test]
    fn replays_waits_in_a_row_as_one() {
        let wait = |millis| Recorded {
            action: Action::Wait,
            template: None,
            waited: Some(Duration::from_millis(millis)),
        };
        let mut replay = Replay::new([wait(1), wait(1)]);
        let tree = Tree::Leaf {
            value: Action::Wait,
        };
        let leaves = tree.leaves();
        // A state every millisecond, and nothing follows the waits.
        let picked: Vec<_> = (0..)
            .map_while(|millis| {
                replay
                    .next(&leaves, Time::from_micros(millis * 1000))
                    .unwrap()
            })
            .collect();
        assert_eq!(picked.len(), 3);
    }
}

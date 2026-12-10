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
    model::{Diverged, Picked, Recorded, Replay, action_key},
    render::Format,
    runner::{self, ControlFlow, PropertiesState, RunStrategy},
    specification::{bundler::bundle, domain::Snapshot, verifier::Verifier},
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

    const STALL_TIMEOUT: Duration = Duration::from_secs(1);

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
        state: &State,
        leaves: &Leaves<'_, Action>,
        _: Option<&Action>,
        _: &[Snapshot],
        _: PropertiesState,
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
    let millis =
        |max| Duration::from_millis(tc.draw(integers::<u64>().max_value(max)));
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
    let waited_max = if act_follows && page.eager {
        waited_original
    } else {
        waited_original.mul_f64(1.5)
    };
    for (time, _) in waits {
        assert!(*time < page.loads_at && *time < waited_max);
    }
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

use anyhow::{Result, anyhow};
use bombadil_schema::Time;
use crossbeam_channel as mpmc;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::{Display, Write as _},
    hash::{DefaultHasher, Hasher},
    io::Write,
    num::NonZeroUsize,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

use rand::{Rng, RngExt, SeedableRng, TryRng, prelude::StdRng};
use stdx::ring_buffer::RingBuffer;

use crate::{
    driver::{
        ActionTemplate, InterfaceDriver, InterfaceSession, OutputWriter, RunId,
        RunState, SessionDeadline,
    },
    model::{Picked, SeededWeightsRun, TemplateRegistry, Weights},
    render::Formatted,
    runner::{
        self, ControlFlow, PropertiesState, PropertyViolation, RunStrategy,
    },
    specification::{domain::Snapshot, verifier::Verifier},
    styled::{bold, red},
    tree::{Leaves, Tree},
};

const FUZZ_WORKER_ACTIONS_COUNT_MAX: usize = 32;

#[derive(Clone, Copy, Debug)]
struct WorkerId(usize);

impl Display for WorkerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
enum WorkerMessage<Session: InterfaceSession> {
    Start {
        worker_id: WorkerId,
        run_id: RunId,
    },
    Step {
        worker_id: WorkerId,
        run_id: RunId,
        time_relative: Duration,
        violations: Vec<PropertyViolation>,
        /// None for the last state of a run, which has no next action.
        action_selected: Option<Session::Action>,
    },
    Failed {
        run_id: RunId,
        error: String,
    },
    SetupFailed(String),
}

#[derive(Debug)]
struct Worker<D: InterfaceDriver> {
    worker_id: WorkerId,
    run_id: Option<RunId>,
    handle: thread::JoinHandle<Option<String>>,
    actions: RingBuffer<
        (
            Duration,
            <<D as InterfaceDriver>::Session as InterfaceSession>::Action,
        ),
        FUZZ_WORKER_ACTIONS_COUNT_MAX,
    >,
    violations_count: u64,
}

impl<D: InterfaceDriver> Worker<D> {
    fn reset(&mut self, run_id: RunId) {
        self.run_id = Some(run_id);
        self.actions = RingBuffer::new(); // TODO: add `.clear()`
        self.violations_count = 0;
    }
}

#[derive(Debug)]
struct FuzzState<D: InterfaceDriver> {
    workers: Vec<Worker<D>>,
    property_violation_run_ids: BTreeMap<String, BTreeSet<RunId>>,
}

#[derive(Debug)]
pub struct FuzzOptions<
    D: InterfaceDriver + Send + Sync + 'static,
    Writer: OutputWriter<D::Session>,
    Rng: TryRng + RngExt,
    MakeStrategy,
> {
    pub rng: Rng,
    pub driver: Arc<D>,
    /// Bundled specification each run builds its verifier from.
    pub specification_bundle: Arc<str>,
    /// Creates the driver-specific strategy that each run uses. It
    /// decides when a run stops and which actions are allowed.
    pub strategy: MakeStrategy,
    pub output_writer: Writer,
    /// Receives the action templates of every run.
    pub templates: Option<TemplateRegistry>,
    /// Learned action weights that every run picks its actions by.
    pub weights:
        Option<Arc<Weights<<D::Session as InterfaceSession>::ActionTemplate>>>,
    pub interrupted: Arc<AtomicBool>,
    pub time_limit_fuzz: Duration,
    pub time_limit_run: Duration,
    pub swarm: bool,
    pub parallelism: NonZeroUsize,
    pub exit_on_violation: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuzzExitReason {
    TimeLimit,
    Interrupted,
    ExitOnViolation,
    WorkersPanicked,
    /// Every worker stopped because it could not set up a run.
    WorkersFailedSetup,
}

#[derive(Debug)]
pub struct FuzzResult {
    pub exit_reason: FuzzExitReason,
    pub runs_count: u64,
    pub property_violation_run_ids: BTreeMap<String, BTreeSet<RunId>>,
    /// The runs that errored, by their error.
    pub run_errors: BTreeMap<String, BTreeSet<RunId>>,
    /// The errors of the workers that stopped because they could not set
    /// up a run.
    pub setup_errors: Vec<String>,
    pub worker_panics: Vec<String>,
}

impl FuzzResult {
    pub fn violation_run_ids(&self) -> BTreeSet<RunId> {
        self.property_violation_run_ids
            .values()
            .flatten()
            .copied()
            .collect()
    }
}

pub fn fuzz<
    D: InterfaceDriver + Send + Sync + 'static,
    Writer: OutputWriter<D::Session> + Send + Sync + 'static,
    Rng: TryRng + RngExt,
    Inner: RunStrategy<D::Session>,
    MakeStrategy: Fn() -> Inner + Send + Sync + 'static,
>(
    FuzzOptions {
        mut rng,
        driver,
        specification_bundle,
        strategy,
        interrupted,
        time_limit_fuzz,
        time_limit_run,
        swarm,
        parallelism,
        exit_on_violation,
        output_writer,
        templates,
        weights,
    }: FuzzOptions<D, Writer, Rng, MakeStrategy>,
) -> Result<FuzzResult>
where
    <<D as InterfaceDriver>::Session as InterfaceSession>::Action: Send + Sync,
    <<D as InterfaceDriver>::Session as InterfaceSession>::ActionTemplate:
        Send + Sync + 'static,
{
    let fuzz_start = Time::from_system_time(SystemTime::now());
    let fuzz_deadline = fuzz_start + time_limit_fuzz;

    let output_writer = Arc::new(Mutex::new(output_writer));
    let strategy = Arc::new(strategy);
    let (worker_tx, worker_rx) = mpmc::unbounded();
    let run_id_next = Arc::new(AtomicU64::new(0));

    let mut workers: Vec<Worker<D>> = Vec::with_capacity(parallelism.get());
    for i in 0..parallelism.get() {
        let worker_tx = worker_tx.clone();
        let worker_id = WorkerId(i);
        let run_id_next = run_id_next.clone();
        let driver = driver.clone();
        let specification_bundle = specification_bundle.clone();
        let strategy = strategy.clone();
        let output_writer = output_writer.clone();
        let templates = templates.clone();
        let weights = weights.clone();
        let seed = rng.next_u64();
        let interrupted = interrupted.clone();
        log::debug!("spawning {worker_id}");
        let handle = thread::Builder::new().stack_size(8 * 1024 * 1024).spawn(
            move || {
                let fuzz_worker_thread = FuzzWorkerThread {
                    driver,
                    specification_bundle,
                    strategy,
                    output_writer,
                    templates,
                    weights,
                    worker_tx,
                    interrupted,
                    seed,
                    time_limit: time_limit_run,
                    fuzz_deadline,
                    worker_id,
                    run_id_next,
                    swarm,
                };
                let outcome = std::panic::catch_unwind(
                    std::panic::AssertUnwindSafe(|| fuzz_worker_thread.run()),
                );
                outcome.err().map(|payload| {
                    let message = payload
                        .downcast_ref::<&'static str>()
                        .map(|s| (*s).to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| {
                            "<non-string panic payload>".to_string()
                        });
                    log::error!("worker {worker_id} panicked: {message}");
                    message
                })
            },
        )?;
        workers.push(Worker {
            worker_id,
            run_id: None,
            handle,
            actions: RingBuffer::new(),
            violations_count: 0,
        });
    }
    // Unless we drop this Sender this the channel will live forever, even after the workers have
    // finished, and the the loop below will never exit.
    drop(worker_tx);

    let fuzz_state = Arc::new(RwLock::new(FuzzState {
        workers,
        property_violation_run_ids: BTreeMap::new(),
    }));

    let finished = Arc::new(AtomicBool::new(false));
    let render_loop_handle = render_loop_spawn(
        interrupted.clone(),
        finished.clone(),
        fuzz_state.clone(),
    );

    let mut runs_count = 0;
    let mut observed = false;
    let mut exit_reason = None;
    let mut setup_errors = Vec::new();
    let mut run_errors: BTreeMap<String, BTreeSet<RunId>> = BTreeMap::new();
    // Runs until every worker has stopped, so that no message is lost when
    // the campaign is interrupted.
    while let Ok(message) = worker_rx.recv() {
        match message {
            WorkerMessage::Start {
                worker_id: WorkerId(worker_index),
                run_id,
            } => {
                let mut state =
                    fuzz_state.write().expect("failed to acquire state lock");
                state.workers[worker_index].reset(run_id);
                runs_count += 1;
            }
            WorkerMessage::Step {
                worker_id: WorkerId(worker_index),
                run_id,
                time_relative,
                action_selected,
                violations,
            } => {
                observed = true;
                let mut state =
                    fuzz_state.write().expect("failed to acquire state lock");

                if let Some(action_selected) = action_selected {
                    state.workers[worker_index]
                        .actions
                        .push((time_relative, action_selected));
                }
                state.workers[worker_index].violations_count +=
                    violations.len() as u64;
                if exit_on_violation
                    && !violations.is_empty()
                    && exit_reason.is_none()
                    && !interrupted.swap(true, Ordering::SeqCst)
                {
                    exit_reason = Some(FuzzExitReason::ExitOnViolation);
                }
                for violation in violations {
                    log::info!(
                        "{}/{}, violation of {}: {:?}",
                        state.workers[worker_index].worker_id,
                        run_id,
                        violation.name,
                        violation.violation
                    );
                    state
                        .property_violation_run_ids
                        .entry(violation.name)
                        .or_default()
                        .insert(run_id);
                }
            }
            WorkerMessage::Failed { run_id, error } => {
                run_errors.entry(error).or_default().insert(run_id);
            }
            WorkerMessage::SetupFailed(error) => setup_errors.push(error),
        };
    }

    let was_interrupted = interrupted.swap(true, Ordering::SeqCst);
    finished.store(true, Ordering::SeqCst);
    render_loop_handle
        .join()
        .map_err(|_| anyhow!("render loop thread panicked"))??;

    let state = Arc::try_unwrap(fuzz_state)
        .unwrap_or_else(|_| panic!("fuzz state still has outstanding refs"))
        .into_inner()
        .expect("failed to get inner fuzz state");
    let mut worker_panics = Vec::new();
    for worker in state.workers {
        let panic = worker
            .handle
            .join()
            .map_err(|_| anyhow!("fuzz run thread panicked"))?;
        worker_panics.extend(panic);
    }

    let exit_reason = exit_reason.unwrap_or(if was_interrupted {
        FuzzExitReason::Interrupted
    } else if worker_panics.len() == parallelism.get() {
        FuzzExitReason::WorkersPanicked
    } else if setup_errors.len() == parallelism.get() {
        FuzzExitReason::WorkersFailedSetup
    } else {
        FuzzExitReason::TimeLimit
    });

    if !observed
        && run_errors.is_empty()
        && setup_errors.is_empty()
        && worker_panics.is_empty()
    {
        anyhow::bail!("fuzz campaign ended before evaluating any state");
    }
    Ok(FuzzResult {
        exit_reason,
        runs_count,
        property_violation_run_ids: state.property_violation_run_ids,
        run_errors,
        setup_errors,
        worker_panics,
    })
}

fn render_loop_spawn<D: InterfaceDriver + 'static>(
    interrupted: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    state: Arc<RwLock<FuzzState<D>>>,
) -> thread::JoinHandle<Result<()>>
where
    <<D as InterfaceDriver>::Session as InterfaceSession>::Action: Send + Sync,
{
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_millis(100));
            let last = finished.load(Ordering::SeqCst);
            let state = if last {
                state.read().expect("failed to acquire state lock")
            } else if let Ok(state) = state.try_read() {
                state
            } else {
                log::warn!("failed to acquire state lock, skipping render");
                continue;
            };
            let mut buffer = String::new();
            const SEP: &str = "  ";
            write!(buffer, "\x1b[2J\x1b[H")?;
            writeln!(
                buffer,
                "{}",
                bold(format_args!(
                    "{:^6}{SEP}{:^3}{SEP}{:^10}{SEP}{:^6}{SEP}{:^9}{SEP}Action",
                    "Worker", "Run", "Violations", "SPS", "Time"
                ))
            )?;
            for worker in &state.workers {
                write!(buffer, "{:^6}", worker.worker_id.0)?;
                write!(buffer, "{SEP}")?;
                write!(
                    buffer,
                    "{:^3}",
                    worker
                        .run_id
                        .map(|id| format!("{}", id))
                        .unwrap_or("-".into())
                )?;
                write!(buffer, "{SEP}")?;
                write!(buffer, "{:^10}", worker.violations_count)?;
                write!(buffer, "{SEP}")?;
                if let Some((action_last_time, action_last)) =
                    worker.actions.last()
                {
                    if worker.actions.len() > 1
                        && let Some(states_per_second) = worker
                            .actions
                            .first()
                            .map(|(action_first_time, _)| {
                                (worker.actions.len() as f64)
                                    / action_last_time
                                        .checked_sub(*action_first_time)
                                        .expect("action times are not ordered")
                                        .as_secs_f64()
                            })
                    {
                        write!(buffer, "{:>6.1}", states_per_second)?;
                    } else {
                        write!(buffer, "{:>6}", "")?;
                    }
                    write!(buffer, "{SEP}")?;

                    writeln!(
                        buffer,
                        "{:>9}{SEP}{}",
                        Formatted(action_last_time),
                        Formatted(action_last)
                    )?;
                } else {
                    writeln!(buffer)?;
                }
            }
            writeln!(buffer)?;
            if !state.property_violation_run_ids.is_empty() {
                writeln!(
                    buffer,
                    "{}\n",
                    bold("Violated properties (and their run IDs):"),
                )?;
            }
            for (property_name, run_ids) in &state.property_violation_run_ids {
                if !run_ids.is_empty() {
                    writeln!(
                        buffer,
                        "{}: {}",
                        red(property_name),
                        run_ids
                            .iter()
                            .map(|id| format!("{id}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )?;
                }
            }

            if !last && interrupted.load(Ordering::SeqCst) {
                writeln!(buffer, "\nShutting down...")?;
            }

            print!("{}", buffer);
            std::io::stdout().flush()?;
            if last {
                return Ok(());
            }
        }
    })
}

struct FuzzWorkerThread<
    D: InterfaceDriver,
    Writer: OutputWriter<D::Session>,
    MakeStrategy,
> {
    driver: Arc<D>,
    specification_bundle: Arc<str>,
    strategy: Arc<MakeStrategy>,
    output_writer: Arc<Mutex<Writer>>,
    templates: Option<TemplateRegistry>,
    weights:
        Option<Arc<Weights<<D::Session as InterfaceSession>::ActionTemplate>>>,
    worker_tx: mpmc::Sender<WorkerMessage<D::Session>>,
    interrupted: Arc<AtomicBool>,
    seed: u64,
    time_limit: Duration,
    fuzz_deadline: Time,
    worker_id: WorkerId,
    run_id_next: Arc<AtomicU64>,
    swarm: bool,
}

impl<
    D: InterfaceDriver,
    Writer: OutputWriter<D::Session>,
    Inner: RunStrategy<D::Session>,
    MakeStrategy: Fn() -> Inner,
> FuzzWorkerThread<D, Writer, MakeStrategy>
{
    #[hotpath::measure]
    fn run(self) {
        let mut rng = StdRng::seed_from_u64(self.seed);

        for iteration in 0.. {
            if self.interrupted.load(Ordering::SeqCst) {
                break;
            }
            let run_id = RunId(self.run_id_next.fetch_add(1, Ordering::SeqCst));
            log::info!(
                "worker {} entering iteration {} (run_id={})",
                self.worker_id,
                iteration,
                run_id,
            );
            let test_start = Time::from_system_time(SystemTime::now());
            let run_deadline = std::time::Instant::now() + self.time_limit;
            if test_start >= self.fuzz_deadline {
                break;
            }
            let run_seed = rng.next_u64();
            let mode = if self.swarm {
                FuzzMode::Swarm {
                    seed: run_seed,
                    action_probability: rng.random_range(0.3..0.8),
                }
            } else {
                FuzzMode::RandomWalk
            };
            let setup = (|| -> Result<_> {
                let verifier = Verifier::new(&self.specification_bundle)?;
                let session =
                    self.driver.new_session_until(run_id, run_deadline)?;
                let writer = self
                    .output_writer
                    .lock()
                    .expect("failed to acquire lock for output writer")
                    .trace_writer(run_id)?;
                Ok((verifier, session, writer))
            })();
            let (verifier, mut session, mut trace_writer) = match setup {
                Ok(ready) => ready,
                Err(error) if error.is::<SessionDeadline>() => break,
                Err(error) => {
                    if !self.interrupted.load(Ordering::SeqCst) {
                        log::error!(
                            "worker {} failed to set up run {run_id}: {error:#}",
                            self.worker_id,
                        );
                        let _ = self.worker_tx.send(
                            WorkerMessage::SetupFailed(format!("{error:#}")),
                        );
                    }
                    break;
                }
            };
            if let Err(error) = self.worker_tx.send(WorkerMessage::Start {
                worker_id: self.worker_id,
                run_id,
            }) {
                log::error!("failed to send worker message: {:#}", error);
            }
            let mut strategy = FuzzStrategy {
                inner: (self.strategy)(),
                observed: false,
                violations: Vec::new(),
                worker_id: self.worker_id,
                run_id,
                rng: StdRng::seed_from_u64(run_seed),
                test_start,
                test_deadline: (test_start + self.time_limit)
                    .min(self.fuzz_deadline),
                worker_tx: self.worker_tx.clone(),
                mode,
                excluded: RefCell::default(),
            };
            let mut weights = self
                .weights
                .clone()
                .map(|weights| SeededWeightsRun::new(weights, run_seed));
            let result = runner::run(
                &mut session,
                &mut strategy,
                verifier,
                &mut trace_writer,
                self.templates.as_ref(),
                weights.as_mut(),
                self.interrupted.clone(),
            );

            match &result {
                Ok(value) => log::info!(
                    "worker {} finished runner::run (iteration={iteration}, run_id={run_id}, result={value:?})",
                    self.worker_id,
                ),
                Err(error) => log::error!(
                    "worker {} run ended with an error (iteration={iteration}, run_id={run_id}): {error:#}",
                    self.worker_id,
                ),
            }
            // A run that the campaign's end or an interrupt cut short before
            // its first state is not a failure of that run.
            let cut_short = match result {
                Ok(ExitReason::TimeLimit) => {
                    strategy.test_deadline == self.fuzz_deadline
                }
                Ok(ExitReason::Interrupted) => true,
                _ => false,
            };
            let failure = match result {
                Ok(ExitReason::Stalled) => Some("driver stalled".to_string()),
                Ok(_) if !strategy.observed && !cut_short => {
                    Some("run ended before evaluating any state".to_string())
                }
                Err(error) => Some(format!("{error:#}")),
                _ => None,
            };
            if let Some(error) = failure
                && let Err(error) =
                    self.worker_tx.send(WorkerMessage::Failed { run_id, error })
            {
                log::error!("failed to send worker message: {:#}", error);
            }

            if log::log_enabled!(log::Level::Debug) && self.swarm {
                for (hash, templates) in strategy.excluded.into_inner() {
                    let mut buffer = String::new();
                    write!(
                        buffer,
                        "worker {} excluded with hash {hash}): ",
                        self.worker_id
                    )
                    .expect("write failed");
                    for template in templates {
                        write!(buffer, "\n{}, ", Formatted(&template))
                            .expect("write failed");
                    }
                    log::debug!("{}", buffer);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ExitReason {
    TimeLimit,
    Stalled,
    Interrupted,
    AllDefinite,
    /// The wrapped driver-specific strategy stopped the run (e.g. because
    /// the program under test exited).
    Stopped,
}

enum FuzzMode {
    Swarm { seed: u64, action_probability: f64 },
    RandomWalk,
}

struct FuzzStrategy<Rng, Session: InterfaceSession, Inner> {
    inner: Inner,
    observed: bool,
    /// The current state's violations, kept from `on_new_state` for the
    /// step that `pick` sends.
    violations: Vec<PropertyViolation>,
    worker_id: WorkerId,
    run_id: RunId,
    rng: Rng,
    test_start: Time,
    test_deadline: Time,
    worker_tx: crossbeam_channel::Sender<WorkerMessage<Session>>,
    mode: FuzzMode,

    /// The templates swarm testing left out, for debug logging.
    excluded: RefCell<HashMap<u64, Vec<Session::ActionTemplate>>>,
}

const SWARM_HASH_BIT_WIDTH: usize = 32;

fn swarm_hash<A>(seed: u64, template: &impl ActionTemplate<A>) -> u64 {
    let mut hasher = DefaultHasher::default();
    hasher.write_u64(seed);
    template.category_hash(&mut hasher);
    hasher.finish()
}

fn swarm_includes<A>(
    seed: u64,
    action_probability: f64,
    template: &impl ActionTemplate<A>,
) -> bool {
    let n = ((swarm_hash(seed, template) >> (64 - SWARM_HASH_BIT_WIDTH))
        as f64)
        / 2.0_f64.powf(SWARM_HASH_BIT_WIDTH as f64);
    n < action_probability
}

/// Swarm testing leaves templates out of `tree`, unless that leaves none.
fn swarm<A, T: ActionTemplate<A>>(
    seed: u64,
    action_probability: f64,
    tree: Tree<T>,
) -> Tree<T> {
    let includes =
        |template: &T| swarm_includes(seed, action_probability, template);
    if tree.any(includes) {
        tree.filter(&includes)
    } else {
        tree
    }
}

impl<Rng: TryRng + RngExt, Session: InterfaceSession, Inner>
    FuzzStrategy<Rng, Session, Inner>
{
    fn send_step(
        &self,
        state: &Session::State,
        action_selected: Option<Session::Action>,
        violations: Vec<PropertyViolation>,
    ) {
        let time_relative = std::time::Duration::from_micros(
            state
                .timestamp()
                .as_micros()
                .saturating_sub(self.test_start.as_micros()),
        );

        if let Err(error) = self.worker_tx.send(WorkerMessage::Step {
            worker_id: self.worker_id,
            run_id: self.run_id,
            time_relative,
            action_selected,
            violations,
        }) {
            log::error!("failed to send worker message: {:#}", error);
        }
    }

    #[hotpath::measure]
    fn pick_action(
        &mut self,
        leaves: &Leaves<'_, Session::ActionTemplate>,
    ) -> Result<Picked<Session::Action>> {
        if leaves.as_slice().is_empty() {
            anyhow::bail!("no actions available");
        }
        Ok(Picked::generate(leaves.pick(&mut self.rng)?, &mut self.rng))
    }
}

impl<
    Session: InterfaceSession,
    Rng: TryRng + RngExt,
    Inner: RunStrategy<Session>,
> RunStrategy<Session> for FuzzStrategy<Rng, Session, Inner>
{
    type StopValue = ExitReason;

    #[hotpath::measure]
    fn on_new_state(
        &mut self,
        state: &Session::State,
        last_action: Option<&Session::Action>,
        snapshots: &[Snapshot],
        properties: PropertiesState<'_>,
    ) -> anyhow::Result<ControlFlow<Self::StopValue, ()>> {
        // The last state of a run can still violate properties, whichever
        // way the run stops.
        self.observed = true;
        let violations = properties.violations.to_vec();

        if properties.all_definite {
            log::info!("all properties are definite, stopping");
            self.send_step(state, None, violations);
            return Ok(ControlFlow::Stop(ExitReason::AllDefinite));
        }

        if Time::from_system_time(SystemTime::now()) >= self.test_deadline {
            log::info!("time limit reached, stopping");
            self.send_step(state, None, violations);
            return Ok(ControlFlow::Stop(ExitReason::TimeLimit));
        }

        if let ControlFlow::Stop(_) = self.inner.on_new_state(
            state,
            last_action,
            snapshots,
            properties,
        )? {
            log::info!("wrapped strategy stopped, stopping");
            self.send_step(state, None, violations);
            return Ok(ControlFlow::Stop(ExitReason::Stopped));
        }

        self.violations = violations;
        Ok(ControlFlow::Continue(()))
    }

    #[hotpath::measure]
    fn pick(
        &mut self,
        state: &Session::State,
        leaves: &Leaves<'_, Session::ActionTemplate>,
    ) -> anyhow::Result<ControlFlow<Self::StopValue, Picked<Session::Action>>>
    {
        let violations = std::mem::take(&mut self.violations);
        let picked = match self.pick_action(leaves) {
            Ok(picked) => picked,
            Err(error) => {
                self.send_step(state, None, violations);
                return Err(error);
            }
        };
        self.send_step(state, Some(picked.action.clone()), violations);
        Ok(ControlFlow::Continue(picked))
    }

    fn deadline(&self) -> Option<Time> {
        Some(self.test_deadline)
    }

    fn on_time_limit(&mut self) -> anyhow::Result<Self::StopValue> {
        Ok(ExitReason::TimeLimit)
    }

    fn on_stalled(&mut self) -> anyhow::Result<Self::StopValue> {
        Ok(ExitReason::Stalled)
    }

    fn on_interrupted(&mut self) -> anyhow::Result<Self::StopValue> {
        Ok(ExitReason::Interrupted)
    }

    fn constrain(
        &self,
        state: &Session::State,
        tree: Tree<Session::ActionTemplate>,
    ) -> Tree<Session::ActionTemplate> {
        let tree = self.inner.constrain(state, tree);
        let FuzzMode::Swarm {
            seed,
            action_probability,
        } = self.mode
        else {
            return tree;
        };
        if log::log_enabled!(log::Level::Debug) {
            let mut excluded = self.excluded.borrow_mut();
            for template in tree.values() {
                if !swarm_includes(seed, action_probability, template) {
                    let entry =
                        excluded.entry(swarm_hash(seed, template)).or_default();
                    // Poor man's set, as we can't require Ord or Hash for
                    // actions.
                    if !entry.contains(template) {
                        entry.push(template.clone());
                    }
                }
            }
        }
        swarm(seed, action_probability, tree)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::generators::{booleans, floats, integers, vecs};
    use hegel::{Generator, TestCase};

    #[derive(Clone, Debug, PartialEq)]
    struct Key(u8);

    impl ActionTemplate<Key> for Key {
        fn generate<R: TryRng + RngExt>(&self, _: &mut R) -> Key {
            self.clone()
        }
        fn accepts(&self, original: &Key) -> bool {
            self == original
        }
        fn category_hash<H: Hasher>(&self, hasher: &mut H) {
            hasher.write_u8(self.0);
        }
        fn contains(&self, other: &Self) -> bool {
            self == other
        }
    }

    /// A branch of leaves and of branches of leaves.
    #[hegel::composite]
    fn trees(tc: &TestCase) -> Tree<Key> {
        let leaves = |tc: &TestCase| -> Vec<(u16, Tree<Key>)> {
            tc.draw_silent(vecs(integers::<u8>()).max_size(4))
                .into_iter()
                .map(|key| (1, Tree::Leaf { value: Key(key) }))
                .collect()
        };
        let mut branches = leaves(tc);
        if tc.draw_silent(booleans()) {
            branches.push((
                1,
                Tree::Branch {
                    branches: leaves(tc),
                },
            ));
        }
        Tree::Branch { branches }
    }

    #[hegel::test]
    fn swarm_keeps_the_included_templates_or_all_when_none_is(tc: TestCase) {
        let tree = tc.draw(trees().print_as_debug());
        let seed = tc.draw(integers::<u64>());
        let action_probability =
            tc.draw(floats::<f64>().min_value(0.0).max_value(1.0));
        let includes =
            |key: &Key| swarm_includes(seed, action_probability, key);

        let swarmed = swarm(seed, action_probability, tree.clone());
        let included: Vec<Key> = tree
            .values()
            .into_iter()
            .filter(|key| includes(key))
            .cloned()
            .collect();
        if included.is_empty() {
            assert_eq!(swarmed, tree);
        } else {
            let kept: Vec<Key> =
                swarmed.values().into_iter().cloned().collect();
            assert_eq!(kept, included);
        }
    }
}

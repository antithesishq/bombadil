//! What the oracle and the bench share: fixture pages served locally, the
//! two drivers set up alike, and sessions driven one action at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bombadil::driver::{DriverEvent, InterfaceDriver, InterfaceSession, RunId};
use bombadil::specification::bundler::bundle;
use bombadil::specification::verifier::Verifier;
use bombadil_bidi::driver::BidiDriver;
use bombadil_bidi::launch::{self, BrowserKind, ConnectOptions};
use bombadil_bidi::options::BidiOptions;
use bombadil_bidi::state::BidiState;
use bombadil_browser::browser::actions::{
    BrowserAction, BrowserActionTemplate,
};
use bombadil_browser::browser::state::{BrowserState, NavigationHistory};
use bombadil_browser::browser_options::{BrowserOptions, Emulation};
use bombadil_browser::chromium::{self, locate::ChromeVariant};
use bombadil_browser::driver::{BrowserDriver, DebuggerOptions};
use bombadil_browser::instrumentation::{BlockRegistry, InstrumentationConfig};
use bombadil_schema::Time;
use serde_json as json;
use tempfile::TempDir;
use url::Url;

const WIDTH: u16 = 1024;
const HEIGHT: u16 = 768;

const STATE_TIMEOUT: Duration = Duration::from_secs(60);

const FIXTURES: &[(&str, &str, &str)] = &[
    ("/", "text/html", include_str!("../fixtures/index.html")),
    (
        "/index.html",
        "text/html",
        include_str!("../fixtures/index.html"),
    ),
    (
        "/second.html",
        "text/html",
        include_str!("../fixtures/second.html"),
    ),
    (
        "/app.js",
        "text/javascript",
        include_str!("../fixtures/app.js"),
    ),
];

const SPECIFICATION: &str = include_str!("../fixtures/spec.ts");

/// The fixtures being served, and what a driver needs to test them.
pub struct Fixture {
    origin: Url,
    specification_bundle: Arc<str>,
    downloads: TempDir,
}

impl Fixture {
    pub fn serve() -> Result<Self> {
        let specification_file =
            tempfile::Builder::new().suffix(".ts").tempfile()?;
        std::fs::write(specification_file.path(), SPECIFICATION)?;
        Ok(Fixture {
            origin: serve_fixtures()?,
            specification_bundle: Arc::from(bundle(
                ".",
                &specification_file.path().display().to_string(),
            )?),
            downloads: tempfile::tempdir()?,
        })
    }

    /// The browser driver, with a headless Chromium.
    pub fn cdp(&self, chrome: ChromeVariant) -> Result<BrowserDriver> {
        Ok(BrowserDriver {
            origin: self.origin.clone(),
            browser_options: BrowserOptions {
                emulation: Emulation {
                    width: WIDTH,
                    height: HEIGHT,
                    device_scale_factor: 1.0,
                },
                create_target: true,
                instrumentation: InstrumentationConfig::all(),
                downloads_directory: self.downloads.path().to_path_buf(),
                grant_permissions: vec![],
                extra_headers: vec![],
                cookies: vec![],
                virtual_time_policy: None,
            },
            debugger_options: DebuggerOptions::Managed {
                launch_options: chromium::LaunchOptions {
                    executable: chromium::locate::executable(chrome)?,
                    headless: true,
                    no_sandbox: true,
                },
            },
            specification_bundle: self.specification_bundle.clone(),
            blocks: BlockRegistry::default(),
        })
    }

    /// The BiDi driver, with a headless browser of the given kind. Firefox
    /// has a single variant.
    pub fn bidi(
        &self,
        kind: BrowserKind,
        chrome: ChromeVariant,
    ) -> Result<BidiDriver> {
        let (executable, chromedriver) = match kind {
            BrowserKind::Chromium => (
                chromium::locate::executable(chrome)?,
                launch::locate("CHROMEDRIVER", "chromedriver")?,
            ),
            BrowserKind::Firefox => {
                (launch::locate("FIREFOX", "firefox")?, Default::default())
            }
        };
        Ok(BidiDriver {
            origin: self.origin.clone(),
            options: BidiOptions {
                width: WIDTH,
                height: HEIGHT,
                create_target: true,
                downloads_directory: self.downloads.path().to_path_buf(),
                grant_permissions: vec![],
                extra_headers: vec![],
                cookies: vec![],
                instrumentation: InstrumentationConfig::all(),
                screenshots: true,
            },
            connect_options: ConnectOptions::Managed(launch::LaunchOptions {
                kind,
                executable,
                chromedriver,
                headless: true,
                no_sandbox: true,
                width: WIDTH,
                height: HEIGHT,
            }),
            specification_bundle: self.specification_bundle.clone(),
            blocks: BlockRegistry::default(),
        })
    }
}

/// Serve the fixtures on a free local port.
fn serve_fixtures() -> Result<Url> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let origin = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                if let Err(error) = respond(stream) {
                    log::debug!("fixture request failed: {error:#}");
                }
            });
        }
    });
    Ok(origin)
}

fn respond(mut stream: TcpStream) -> Result<()> {
    let mut request_line = String::new();
    let mut reader = BufReader::new(stream.try_clone()?);
    reader.read_line(&mut request_line)?;
    // The rest of the request has to be read before the browser will take
    // the response.
    let mut header = String::new();
    while reader.read_line(&mut header)? > 2 {
        header.clear();
    }
    let target = request_line.split(' ').nth(1).unwrap_or("/");
    let path = target.split(['?', '#']).next().unwrap_or("/");
    let fixture = FIXTURES.iter().find(|(name, _, _)| *name == path);
    let (status, content_type, body) = match fixture {
        Some((_, content_type, body)) => ("200 OK", *content_type, *body),
        None => ("404 Not Found", "text/plain", "not found"),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n\
         content-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

/// What the two drivers must agree on, read from their different states.
pub trait Observed {
    fn url(&self) -> &Url;
    fn title(&self) -> &str;
    fn navigation_history(&self) -> &NavigationHistory;
    fn branches(&self) -> &[u32];
}

impl Observed for BrowserState {
    fn url(&self) -> &Url {
        &self.url
    }
    fn title(&self) -> &str {
        &self.title
    }
    fn navigation_history(&self) -> &NavigationHistory {
        &self.navigation_history
    }
    fn branches(&self) -> &[u32] {
        &self.coverage.branches
    }
}

impl Observed for BidiState {
    fn url(&self) -> &Url {
        &self.url
    }
    fn title(&self) -> &str {
        &self.title
    }
    fn navigation_history(&self) -> &NavigationHistory {
        &self.navigation_history
    }
    fn branches(&self) -> &[u32] {
        &self.coverage.branches
    }
}

/// What a driver saw in one state. Screenshots and times are left out.
pub struct Observation {
    pub url: String,
    pub title: String,
    pub back: Vec<String>,
    pub forward: Vec<String>,
    /// Coverage blocks run since the previous state.
    pub branches: BTreeSet<u32>,
    pub snapshots: BTreeMap<String, json::Value>,
    /// The actions on offer, by their templates as JSON. The specification
    /// offers them in no stable order, so this is also the order they are
    /// drawn in.
    pub actions: BTreeMap<String, BrowserActionTemplate>,
}

impl Observation {
    /// What differs from the other driver's observation, one line each.
    pub fn differences(&self, bidi: &Observation) -> Vec<String> {
        let mut differences = Vec::new();
        let mut compare = |what: &str, cdp: String, bidi: String| {
            if cdp != bidi {
                differences
                    .push(format!("{what}:\n  cdp:  {cdp}\n  bidi: {bidi}"));
            }
        };
        compare("url", self.url.clone(), bidi.url.clone());
        compare("title", self.title.clone(), bidi.title.clone());
        compare("back", self.back.join(" "), bidi.back.join(" "));
        compare("forward", self.forward.join(" "), bidi.forward.join(" "));
        compare(
            "branches",
            format!("{:?}", self.branches),
            format!("{:?}", bidi.branches),
        );
        let missing = json::Value::String("<missing>".into());
        let names: BTreeSet<&String> =
            self.snapshots.keys().chain(bidi.snapshots.keys()).collect();
        for name in names {
            compare(
                &format!("snapshot {name}"),
                self.snapshots.get(name).unwrap_or(&missing).to_string(),
                bidi.snapshots.get(name).unwrap_or(&missing).to_string(),
            );
        }
        for action in self.actions.keys() {
            if !bidi.actions.contains_key(action) {
                differences.push(format!("action only in cdp: {action}"));
            }
        }
        for action in bidi.actions.keys() {
            if !self.actions.contains_key(action) {
                differences.push(format!("action only in bidi: {action}"));
            }
        }
        differences
    }
}

pub struct Side<Session: InterfaceSession> {
    name: &'static str,
    session: Session,
    verifier: Verifier,
    pub state: Arc<Session::State>,
    last_action: Option<BrowserAction>,
}

impl<Session: InterfaceSession> Drop for Side<Session> {
    fn drop(&mut self) {
        if let Err(error) = self.session.terminate() {
            log::debug!("{}: failed to terminate: {error:#}", self.name);
        }
    }
}

impl<Session> Side<Session>
where
    Session: InterfaceSession<
            Action = BrowserAction,
            ActionTemplate = BrowserActionTemplate,
        >,
    Session::State: Observed,
{
    pub fn start(
        name: &'static str,
        driver: &impl InterfaceDriver<Session = Session>,
    ) -> Result<Self> {
        let (mut session, verifier) = driver
            .new_session(RunId::default())
            .with_context(|| format!("{name}: failed to start"))?;
        let state = next_state(name, &mut session)?;
        Ok(Side {
            name,
            session,
            verifier,
            state,
            last_action: None,
        })
    }

    /// The current state as the specification sees it, and the actions it
    /// offers there.
    pub fn observe(&mut self) -> Result<Observation> {
        let snapshots = self
            .session
            .extract_snapshots(self.state.clone(), self.last_action.as_ref())
            .with_context(|| format!("{}: extractors failed", self.name))?;
        let step = self.verifier.step::<BrowserActionTemplate>(
            &snapshots,
            Time::from_system_time(Session::state_timestamp(&self.state)),
        )?;
        let actions = step
            .actions
            .leaves()
            .as_slice()
            .iter()
            .map(|(template, _)| {
                Ok((json::to_string(template)?, (*template).clone()))
            })
            .collect::<Result<_>>()?;

        let history = self.state.navigation_history();
        let urls = |entries: &[bombadil_browser::browser::state::NavigationEntry]| {
            entries.iter().map(|entry| entry.url.to_string()).collect()
        };
        let observation = Observation {
            url: self.state.url().to_string(),
            title: self.state.title().to_string(),
            back: urls(&history.back),
            forward: urls(&history.forward),
            branches: self.state.branches().iter().copied().collect(),
            snapshots: snapshots
                .into_iter()
                .map(|snapshot| {
                    let name = snapshot
                        .name
                        .unwrap_or_else(|| snapshot.index.to_string());
                    (name, snapshot.value)
                })
                .collect(),
            actions,
        };
        Ok(observation)
    }

    pub fn apply(&mut self, action: BrowserAction) -> Result<()> {
        self.session
            .apply(action.clone(), self.state.clone())
            .with_context(|| format!("{}: failed to apply", self.name))?;
        self.last_action = Some(action);
        self.state = next_state(self.name, &mut self.session)?;
        Ok(())
    }
}

fn next_state<Session: InterfaceSession>(
    name: &str,
    session: &mut Session,
) -> Result<Arc<Session::State>> {
    let deadline = Instant::now() + STATE_TIMEOUT;
    while Instant::now() < deadline {
        match session.next_event(Duration::from_millis(200)) {
            Some(DriverEvent::StateChanged(state)) => return Ok(state),
            Some(DriverEvent::Error(error)) => bail!("{name}: {error:#}"),
            Some(DriverEvent::Timeout) => {}
            None => bail!("{name}: the driver closed"),
        }
    }
    bail!("{name}: no state within {STATE_TIMEOUT:?}")
}

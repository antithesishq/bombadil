use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use bidi::protocol::session;
use bidi::{Connection, webdriver};
use crossbeam_channel as mpmc;
use serde_json as json;
use tempfile::TempDir;
use url::Url;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKind {
    Chromium,
    Firefox,
}

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub kind: BrowserKind,
    pub executable: PathBuf,
    /// Chromium is only reachable over BiDi through chromedriver.
    pub chromedriver: PathBuf,
    pub headless: bool,
    pub no_sandbox: bool,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone)]
pub enum ConnectOptions {
    Managed(LaunchOptions),
    /// A BiDi WebSocket (`ws://`) or a WebDriver server (`http://`).
    External(Url),
}

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Find an executable by the environment variable naming it, or else by its
/// name on the `PATH`.
pub fn locate(variable: &str, name: &str) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(variable)
        && !path.is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|directory| directory.join(name))
        .find(|path| path.is_file())
        .ok_or_else(|| {
            anyhow!(
                "could not find {name} on the PATH, set {variable} to \
                 its location"
            )
        })
}

/// A BiDi session, with the browser processes when we launched them.
pub struct Launched {
    pub connection: Connection,
    web_driver_session: Option<(Url, String)>,
    // Dropped last, after the session is ended.
    _processes: Vec<Process>,
}

impl Launched {
    pub fn new(options: &ConnectOptions) -> Result<Self> {
        match options {
            ConnectOptions::Managed(options) => match options.kind {
                BrowserKind::Chromium => launch_chromium(options),
                BrowserKind::Firefox => launch_firefox(options),
            },
            ConnectOptions::External(url) => {
                if matches!(url.scheme(), "ws" | "wss") {
                    Ok(Launched {
                        connection: connect_and_start(url.as_str())?,
                        web_driver_session: None,
                        _processes: vec![],
                    })
                } else {
                    connect_web_driver(url, capabilities(), vec![])
                }
            }
        }
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        let _ = self.connection.close();
        if let Some((web_driver, session_id)) = &self.web_driver_session
            && let Err(error) =
                webdriver::session_delete(web_driver, session_id)
        {
            log::debug!("failed to delete WebDriver session: {error:#}");
        }
    }
}

/// Dialogs are accepted so they never block a test.
fn capabilities() -> json::Map<String, json::Value> {
    json::Map::from_iter([(
        "unhandledPromptBehavior".to_string(),
        json::json!({"default": "accept"}),
    )])
}

fn connect_and_start(web_socket: &str) -> Result<Connection> {
    let connection = Connection::connect(web_socket)
        .with_context(|| format!("failed to connect to {web_socket}"))?;
    // A browser that has just started can take a while to answer.
    connection.send_timeout(
        session::New {
            capabilities: json::json!({"alwaysMatch": capabilities()}),
        },
        STARTUP_TIMEOUT,
    )?;
    Ok(connection)
}

fn connect_web_driver(
    web_driver: &Url,
    capabilities: json::Map<String, json::Value>,
    processes: Vec<Process>,
) -> Result<Launched> {
    let session = webdriver::session_new(web_driver, capabilities)?;
    let connection = Connection::connect(session.web_socket_url.as_str())
        .with_context(|| {
            format!("failed to connect to {}", session.web_socket_url)
        })?;
    Ok(Launched {
        connection,
        web_driver_session: Some((web_driver.clone(), session.session_id)),
        _processes: processes,
    })
}

fn launch_chromium(options: &LaunchOptions) -> Result<Launched> {
    let port = available_port()?;
    let mut command = Command::new(&options.chromedriver);
    command.arg(format!("--port={port}"));
    let (process, lines) = Process::spawn(command, "chromedriver", None)?;
    await_line(&lines, "chromedriver", |line| {
        line.contains("started successfully").then_some(())
    })?;

    let mut arguments = vec![
        format!("--window-size={},{}", options.width, options.height),
        // Scroll instantly, so a scroll is finished when we capture state.
        "--disable-smooth-scrolling".to_string(),
        // State captures wait for a frame and screenshots for compositor
        // frames, so uncap rendering instead of waiting for 60 Hz ticks.
        // Removes the compositor's BeginFrame rate limit.
        "--disable-frame-rate-limit".to_string(),
        // Stops GPU buffer swaps from still blocking on display vsync.
        "--disable-gpu-vsync".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-component-update".to_string(),
        "--disable-domain-reliability".to_string(),
        "--no-pings".to_string(),
        "--use-mock-keychain".to_string(),
        "--disable-background-timer-throttling".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        // A document we instrumented has no address as far as Chromium knows,
        // so its requests to a local server would be blocked.
        "--disable-features=LocalNetworkAccessChecks".to_string(),
    ];
    if options.headless {
        arguments.push("--headless=new".to_string());
    }
    if options.no_sandbox {
        arguments.push("--no-sandbox".to_string());
        arguments.push("--disable-setuid-sandbox".to_string());
        arguments.push("--disable-dev-shm-usage".to_string());
    }
    let mut capabilities = capabilities();
    capabilities.insert(
        "goog:chromeOptions".to_string(),
        json::json!({"binary": options.executable, "args": arguments}),
    );
    let web_driver = Url::parse(&format!("http://127.0.0.1:{port}"))?;
    connect_web_driver(&web_driver, capabilities, vec![process])
}

/// `layout.frame_rate` runs Firefox's refresh driver at 1000 Hz instead of
/// 60 Hz (0 or negative falls back to vsync), so the frame wait before each
/// state capture does not stall for a 16 ms tick.
const FIREFOX_PREFERENCES: &str = r#"
user_pref("general.smoothScroll", false);
user_pref("layout.frame_rate", 1000);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("app.update.auto", false);
user_pref("browser.sessionstore.resume_from_crash", false);
"#;

fn launch_firefox(options: &LaunchOptions) -> Result<Launched> {
    let profile = TempDir::with_prefix("firefox_profile_")?;
    std::fs::write(profile.path().join("user.js"), FIREFOX_PREFERENCES)?;

    let port = available_port()?;
    let mut command = Command::new(&options.executable);
    command
        .arg("--no-remote")
        .arg("--profile")
        .arg(profile.path())
        .arg(format!("--remote-debugging-port={port}"))
        .arg(format!("--width={}", options.width))
        .arg(format!("--height={}", options.height));
    if options.headless {
        command.arg("--headless");
    }
    let (process, lines) = Process::spawn(command, "firefox", Some(profile))?;
    let web_socket = await_line(&lines, "firefox", |line| {
        line.strip_prefix("WebDriver BiDi listening on ")
            .map(|address| format!("{}/session", address.trim()))
    })?;

    Ok(Launched {
        connection: connect_and_start(&web_socket)?,
        web_driver_session: None,
        _processes: vec![process],
    })
}

fn available_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// Wait for a line of the process's output that `select` accepts.
fn await_line<T>(
    lines: &mpmc::Receiver<String>,
    name: &str,
    select: impl Fn(&str) -> Option<T>,
) -> Result<T> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        match lines.recv_deadline(deadline) {
            Ok(line) => {
                if let Some(selected) = select(&line) {
                    return Ok(selected);
                }
            }
            Err(mpmc::RecvTimeoutError::Timeout) => {
                bail!("timed out waiting for {name} to start")
            }
            Err(mpmc::RecvTimeoutError::Disconnected) => {
                bail!("{name} exited before it was ready")
            }
        }
    }
}

/// Kills the process group on drop, then removes its directory.
struct Process {
    child: Child,
    name: &'static str,
    _directory: Option<TempDir>,
}

impl Process {
    /// Spawn in a new process group, with its output available by line.
    fn spawn(
        mut command: Command,
        name: &'static str,
        directory: Option<TempDir>,
    ) -> Result<(Self, mpmc::Receiver<String>)> {
        #[cfg(unix)]
        command.process_group(0);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        log::info!("spawning: {command:?}");
        let mut child = command
            .spawn()
            .with_context(|| format!("failed to start {name}: {command:?}"))?;

        let (lines_tx, lines_rx) = mpmc::unbounded();
        let stdout = child.stdout.take().ok_or(anyhow!("no stdout"))?;
        let stderr = child.stderr.take().ok_or(anyhow!("no stderr"))?;
        for output in [
            Box::new(stdout) as Box<dyn std::io::Read + Send>,
            Box::new(stderr),
        ] {
            let lines_tx = lines_tx.clone();
            thread::spawn(move || {
                for line in BufReader::new(output).lines() {
                    let Ok(line) = line else { break };
                    log::debug!("{name}: {line}");
                    // Nobody listens after startup.
                    let _ = lines_tx.send(line);
                }
            });
        }
        Ok((
            Process {
                child,
                name,
                _directory: directory,
            },
            lines_rx,
        ))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(unix)]
        let result = {
            // SAFETY: the child leads its own process group.
            let pid = self.child.id() as libc::pid_t;
            if unsafe { libc::killpg(pid, libc::SIGKILL) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        };
        #[cfg(not(unix))]
        let result = self.child.kill();
        if let Err(error) = result {
            log::error!("failed to kill {}: {error}", self.name);
        }
        if let Err(error) = self.child.wait() {
            log::error!("failed to await killed {}: {error}", self.name);
        }
    }
}

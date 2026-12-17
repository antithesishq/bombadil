use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use bidi::protocol::session;
use bidi::{Connection, webdriver};
use bombadil_browser::chromium::locate::{ChromeVariant, executable};
use crossbeam_channel as mpmc;
use serde_json as json;
use tempfile::TempDir;
use url::Url;

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::SocketAddr;
use std::os::unix::process::CommandExt;

#[derive(Debug)]
pub enum BrowserKind {
    Chromium {
        browser: PathBuf,
        chromedriver: PathBuf,
        no_sandbox: bool,
    },
    Firefox(PathBuf),
    Ladybird(PathBuf),
}

impl BrowserKind {
    pub fn chromium(variant: ChromeVariant, no_sandbox: bool) -> Result<Self> {
        Ok(Self::Chromium {
            chromedriver: locate("CHROMEDRIVER", "chromedriver")?,
            browser: executable(variant)?,
            no_sandbox,
        })
    }

    pub fn firefox() -> Result<Self> {
        Ok(Self::Firefox(locate("FIREFOX", "firefox")?))
    }

    pub fn ladybird() -> Result<Self> {
        Ok(Self::Ladybird(locate("LADYBIRD_WEBDRIVER", "WebDriver")?))
    }
}

#[derive(Debug)]
pub struct LaunchOptions {
    pub kind: BrowserKind,
    pub headless: bool,
    pub width: u16,
    pub height: u16,
    /// Extra command line options for the browser, after our own.
    pub browser_options: Vec<String>,
}

#[derive(Debug)]
pub enum ConnectOptions {
    Managed(LaunchOptions),
    /// A BiDi WebSocket (`ws://`) or a WebDriver server (`http://`).
    External(Url),
}

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Find an executable by the environment variable naming it, or else by its
/// name on the `PATH`.
fn locate(variable: &str, name: &str) -> Result<PathBuf> {
    let executable = |path: &PathBuf| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Some(path) = std::env::var_os(variable)
        && !path.is_empty()
    {
        let path = PathBuf::from(path);
        if !executable(&path) {
            bail!("{variable} does not point to an executable file");
        }
        return Ok(path);
    }
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|directory| directory.join(name))
        .chain((cfg!(target_os = "macos") && name == "firefox").then(|| {
            PathBuf::from("/Applications/Firefox.app/Contents/MacOS/firefox")
        }))
        .find(executable)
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
    web_driver_session: Option<WebDriverSession>,
    // Dropped last, after the session is ended.
    _process: Option<Process>,
}

impl Launched {
    pub fn new(options: &ConnectOptions) -> Result<Self> {
        match options {
            ConnectOptions::Managed(options) => match &options.kind {
                BrowserKind::Chromium {
                    browser,
                    chromedriver,
                    no_sandbox,
                } => {
                    launch_chromium(options, browser, chromedriver, *no_sandbox)
                }
                BrowserKind::Firefox(browser) => {
                    launch_firefox(options, browser)
                }
                BrowserKind::Ladybird(driver) => {
                    launch_ladybird(options, driver)
                }
            },
            ConnectOptions::External(url) => {
                if matches!(url.scheme(), "ws" | "wss") {
                    Ok(Launched {
                        connection: connect_and_start(url.as_str())?,
                        web_driver_session: None,
                        _process: None,
                    })
                } else {
                    connect_web_driver(url, capabilities(), None)
                }
            }
        }
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        self.connection.expect_close();
        if self.web_driver_session.is_none() {
            let _ = self.connection.send(session::End::default());
        }
        let _ = self.connection.close();
    }
}
struct WebDriverSession {
    url: Url,
    id: String,
}
impl Drop for WebDriverSession {
    fn drop(&mut self) {
        if let Err(error) = webdriver::session_delete(&self.url, &self.id) {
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
    process: Option<Process>,
) -> Result<Launched> {
    let session = webdriver::session_new(web_driver, capabilities)?;
    let guard = WebDriverSession {
        url: web_driver.clone(),
        id: session.session_id,
    };
    let connection = Connection::connect(session.web_socket_url.as_str())
        .with_context(|| {
            format!("failed to connect to {}", session.web_socket_url)
        })?;
    Ok(Launched {
        connection,
        web_driver_session: Some(guard),
        _process: process,
    })
}

fn launch_chromium(
    options: &LaunchOptions,
    browser: &std::path::Path,
    chromedriver: &std::path::Path,
    no_sandbox: bool,
) -> Result<Launched> {
    let port = available_port()?;
    let mut command = Command::new(chromedriver);
    command.arg(format!("--port={port}"));
    let profile = TempDir::with_prefix("chromium_profile_")?;
    let directory = format!("--user-data-dir={}", profile.path().display());
    let crash_dumps = format!("--crash-dumps-dir={}", profile.path().display());
    let (process, lines) = Process::spawn(command, "chromedriver", profile)?;
    await_line(&lines, "chromedriver", |line| {
        line.contains("started successfully").then_some(())
    })?;

    let mut arguments = vec![
        format!("--window-size={},{}", options.width, options.height),
        // Scroll instantly, so a scroll is finished when we capture state.
        "--disable-smooth-scrolling".to_string(),
        directory,
        crash_dumps,
        "--no-crashpad".to_string(),
        "--disable-crash-reporter".to_string(),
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
        arguments.push("--disable-frame-rate-limit".into());
        arguments.push("--headless=new".to_string());
    }
    if no_sandbox {
        arguments.push("--no-sandbox".to_string());
        arguments.push("--disable-setuid-sandbox".to_string());
        arguments.push("--disable-dev-shm-usage".to_string());
    }
    arguments.extend(options.browser_options.iter().cloned());
    let mut capabilities = capabilities();
    capabilities.insert(
        "goog:chromeOptions".to_string(),
        json::json!({"binary": browser, "args": arguments}),
    );
    let web_driver = Url::parse(&format!("http://127.0.0.1:{port}"))?;
    connect_web_driver(&web_driver, capabilities, Some(process))
}

const FIREFOX_PREFERENCES: &str = r#"
user_pref("general.smoothScroll", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("app.update.auto", false);
user_pref("browser.sessionstore.resume_from_crash", false);
"#;

fn launch_firefox(
    options: &LaunchOptions,
    browser: &std::path::Path,
) -> Result<Launched> {
    let profile = TempDir::with_prefix("firefox_profile_")?;
    let mut preferences = FIREFOX_PREFERENCES.to_owned();
    if options.headless {
        preferences.push_str(r#"user_pref("layout.frame_rate", 1000);"#);
    }
    std::fs::write(profile.path().join("user.js"), preferences)?;

    let mut command = Command::new(browser);
    command
        .arg("--no-remote")
        .arg("--profile")
        .arg(profile.path())
        .arg("--remote-debugging-port=0")
        .arg(format!("--width={}", options.width))
        .arg(format!("--height={}", options.height));
    if options.headless {
        command.arg("--headless");
    }
    command.args(&options.browser_options);
    let (process, lines) = Process::spawn(command, "firefox", profile)?;
    let web_socket = await_line(&lines, "firefox", |line| {
        line.strip_prefix("WebDriver BiDi listening on ")
            .map(|address| format!("{}/session", address.trim()))
    })?;

    Ok(Launched {
        connection: connect_and_start(&web_socket)?,
        web_driver_session: None,
        _process: Some(process),
    })
}

fn launch_ladybird(
    options: &LaunchOptions,
    driver: &std::path::Path,
) -> Result<Launched> {
    let directory = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let mut builder = tempfile::Builder::new();
    builder.permissions(std::fs::Permissions::from_mode(0o700));
    // Leave room for WebDriver's PID and session UUID in the Unix socket path.
    let runtime = directory.iter().chain([&std::env::temp_dir()])
        .filter(|path| path.is_absolute())
        .filter_map(|path| builder.tempdir_in(path).ok())
        .find(|dir| {
            SocketAddr::from_pathname(dir.path().join(
                "webdriver/session_2147483647_00000000-0000-0000-0000-000000000000",
            )).is_ok()
        })
        .map_or_else(|| builder.tempdir_in("/tmp"), Ok)?;
    let mut command = Command::new(driver);
    command
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args(["--listen-address", "127.0.0.1", "--port", "0"])
        .arg("--profile-path")
        .arg(runtime.path().join("profile"));
    if options.headless {
        command.arg("--headless");
    } else if let Some(directory) = directory {
        if let Some(display) = std::env::var_os("WAYLAND_DISPLAY") {
            if !display.is_empty() {
                command.env("WAYLAND_DISPLAY", directory.join(display));
            }
        } else if directory.join("wayland-0").exists() {
            // Setting WAYLAND_DISPLAY here would make Qt prefer Wayland over X11.
            std::os::unix::fs::symlink(
                directory.join("wayland-0"),
                runtime.path().join("wayland-0"),
            )?;
        }
    }
    command.args(&options.browser_options);
    let name = "Ladybird WebDriver";
    let (process, lines) = Process::spawn(command, name, runtime)?;
    let port = await_line(&lines, name, |line| {
        line.strip_prefix("Listening on 127.0.0.1:")?
            .trim()
            .parse::<u16>()
            .ok()
    })?;
    let web_driver = Url::parse(&format!("http://127.0.0.1:{port}"))?;
    connect_web_driver(&web_driver, capabilities(), Some(process))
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
    const RECENT_MAX: usize = 20;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let mut recent = std::collections::VecDeque::with_capacity(RECENT_MAX);
    let format_output = |recent: &std::collections::VecDeque<String>| {
        if recent.is_empty() {
            String::new()
        } else {
            format!(
                "\n{}",
                recent.iter().cloned().collect::<Vec<_>>().join("\n")
            )
        }
    };
    loop {
        match lines.recv_deadline(deadline) {
            Ok(line) => {
                if let Some(selected) = select(&line) {
                    return Ok(selected);
                }
                if recent.len() == RECENT_MAX {
                    recent.pop_front();
                }
                recent.push_back(line);
            }
            Err(mpmc::RecvTimeoutError::Timeout) => {
                bail!(
                    "timed out waiting for {name} to start{}",
                    format_output(&recent)
                )
            }
            Err(mpmc::RecvTimeoutError::Disconnected) => {
                bail!(
                    "{name} exited before it was ready{}",
                    format_output(&recent)
                )
            }
        }
    }
}

/// Kills the process group on drop, then removes its directory.
struct Process {
    child: Child,
    name: &'static str,
    _directory: TempDir,
}

impl Process {
    /// Spawn in a new process group, with its output available by line.
    fn spawn(
        mut command: Command,
        name: &'static str,
        directory: TempDir,
    ) -> Result<(Self, mpmc::Receiver<String>)> {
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
        let result = {
            // SAFETY: the child leads its own process group.
            let pid = self.child.id() as libc::pid_t;
            if unsafe { libc::killpg(pid, libc::SIGKILL) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        };
        if let Err(error) = result {
            log::error!("failed to kill {}: {error}", self.name);
        }
        if let Err(error) = self.child.wait() {
            log::error!("failed to await killed {}: {error}", self.name);
        }
    }
}

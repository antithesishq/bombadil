use anyhow::anyhow;
use axum::{
    Router,
    extract::{
        Path,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::get,
};
use bombadil_bidi::{
    driver::BidiDriver,
    launch::{self, BrowserKind, ConnectOptions},
};
use bombadil_browser_integration_tests::{Semaphore, SemaphoreGuard};
use bombadil_schema::{Time, markup};
use futures_util::stream::{self, Stream};
use rand::SeedableRng;
use std::{
    collections::{BTreeSet, HashMap},
    convert::Infallible,
    sync::{Arc, Mutex, atomic::AtomicBool},
};
use std::{
    fmt::Display,
    sync::Once,
    time::{Duration, SystemTime},
};
use std::{io::Write, sync::OnceLock, thread};
use tempfile::{NamedTempFile, TempDir};
use tokio_stream::StreamExt as _;
use tower_http::services::ServeDir;
use url::Url;

use bombadil::{
    driver::{InterfaceSession, TraceWriter},
    specification::{bundler::bundle, verifier::Verifier},
    styled,
};
use bombadil_browser::{
    browser::actions::{BrowserAction, BrowserActionTemplate},
    browser::state::CapturedState,
    browser_options::{BrowserOptions, Emulation, VirtualTimePolicy},
    chromium::{self, LaunchOptions},
    convert::ToSchema,
    cookie::BrowserCookie,
    driver::{BrowserDriver, DebuggerOptions},
    header::HeaderValue,
    instrumentation::{self, BlockRegistry, InstrumentationConfig},
    match_pattern::MatchPattern,
    runner,
    strategy::{ExitReason, TestResult, TestStrategy},
};

static INIT: Once = Once::new();
static TEST_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

fn acquire<'a>() -> SemaphoreGuard<'a> {
    TEST_SEMAPHORE.get_or_init(|| Semaphore::new(4)).acquire()
}

fn setup() {
    INIT.call_once(|| {
        let env = env_logger::Env::default().default_filter_or("debug");
        env_logger::Builder::from_env(env)
            .format_timestamp_millis()
            .format_target(true)
            .is_test(true)
            .filter_module("html5ever", log::LevelFilter::Warn)
            // Until we hav a fix for https://github.com/mattsse/chromiumoxide/issues/287
            .filter_module("chromiumoxide::browser", log::LevelFilter::Error)
            .init();
    });
}

enum Expect {
    Definite,
    Error { substring: &'static str },
    Success,
}

impl Display for Expect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Expect::Error { substring } => {
                write!(f, "expecting an error with substring {:?}", substring)
            }
            Expect::Definite => write!(f, "expecting all properties definite"),
            Expect::Success => write!(f, "expecting success"),
        }
    }
}

fn chrome_variant(
    requires_full_browser: bool,
) -> chromium::locate::ChromeVariant {
    use chromium::locate::ChromeVariant;
    if requires_full_browser {
        return ChromeVariant::Full;
    }
    match std::env::var("BOMBADIL_TEST_CHROME_VARIANT").as_deref() {
        Ok("headless-shell") => ChromeVariant::HeadlessShell,
        Ok("full") | Err(_) => ChromeVariant::Full,
        Ok(other) => panic!("unknown BOMBADIL_TEST_CHROME_VARIANT: {other}"),
    }
}

fn bidi_browser() -> Option<String> {
    std::env::var("BOMBADIL_TEST_BIDI_BROWSER").ok()
}
struct BrowserIntegrationTest<'a> {
    seed: u64,
    name: &'a str,
    expect: Expect,
    time_limit: Option<Duration>,
    state_interval_max: Option<Duration>,
    specification: Option<&'a str>,
    grant_permissions: Vec<String>,
    extra_headers: Vec<(String, HeaderValue)>,
    cookies: Vec<BrowserCookie>,
    allow_urls: Option<Vec<bombadil_browser::match_pattern::MatchPattern>>,
    file_origin: bool,
    blocks_hit_expected: bool,
    instrumentation: InstrumentationConfig,
    requires_full_browser: bool,
    screenshots: bool,
    screenshot_check: Option<ScreenshotCheck>,
    block_table_expected: Vec<serde_json::Value>,
    virtual_time_policy: Option<VirtualTimePolicy>,
}

/// A boolean extractor, and the size a screenshot only exceeds when showing
/// the page with the extractor being true.
#[derive(Clone, Copy)]
struct ScreenshotCheck {
    extractor: &'static str,
    bytes: usize,
}

/// Share of screenshots that may lag behind their state when frames are not
/// controlled, as a screencast frame can arrive too late.
const STALE_SCREENSHOTS_SCREENCAST_MAX: f64 = 0.25;

impl<'a> BrowserIntegrationTest<'a> {
    fn new(name: &'a str) -> Self {
        Self {
            seed: rand::random(),
            name,
            expect: Expect::Success,
            time_limit: None,
            state_interval_max: None,
            specification: None,
            grant_permissions: if bidi_browser().is_some() {
                vec![]
            } else {
                vec![
                    "local-network-access".to_string(),
                    "local-network".to_string(),
                    "loopback-network".to_string(),
                ]
            },
            extra_headers: vec![],
            cookies: vec![],
            allow_urls: None,
            file_origin: false,
            blocks_hit_expected: false,
            instrumentation: InstrumentationConfig::default(),
            requires_full_browser: false,
            screenshots: true,
            block_table_expected: vec![],
            screenshot_check: None,
            virtual_time_policy: Some(VirtualTimePolicy::Advance),
        }
    }

    #[allow(dead_code, reason = "can be overridden to reproduce failures")]
    fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    fn expect_definite(mut self) -> Self {
        self.expect = Expect::Definite;
        self
    }

    fn expect_error(mut self, substring: &'static str) -> Self {
        self.expect = Expect::Error { substring };
        self
    }

    /// Fail unless some state after an action records a block as run.
    fn expect_blocks_hit(mut self) -> Self {
        self.blocks_hit_expected = true;
        self
    }

    fn instrumentation(mut self, config: InstrumentationConfig) -> Self {
        self.instrumentation = config;
        self
    }

    fn no_screenshots(mut self) -> Self {
        self.screenshots = false;
        self
    }

    fn expect_block_table(mut self, blocks: Vec<serde_json::Value>) -> Self {
        self.block_table_expected = blocks;
        self
    }

    fn time_limit(mut self, duration: Duration) -> Self {
        self.time_limit = Some(duration);
        self
    }

    /// Fail if no state is captured within this interval, including up to the
    /// end of the test.
    fn state_interval_max(mut self, interval: Duration) -> Self {
        self.state_interval_max = Some(interval);
        self
    }

    fn specification(mut self, specification: &'a str) -> Self {
        self.specification = Some(specification);
        self
    }

    fn expect_fresh_screenshots(
        mut self,
        extractor: &'static str,
        bytes: usize,
    ) -> Self {
        self.screenshot_check = Some(ScreenshotCheck { extractor, bytes });
        self
    }

    /// Run with full Chrome/Chromium rather than chrome-headless-shell.
    fn requires_full_browser(mut self) -> Self {
        self.requires_full_browser = true;
        self
    }

    fn grant_permissions(mut self, permissions: Vec<String>) -> Self {
        self.grant_permissions = permissions;
        self
    }

    fn extra_headers(mut self, headers: HashMap<String, String>) -> Self {
        self.extra_headers = headers
            .into_iter()
            .map(|(name, value)| {
                let value = HeaderValue::new(&name, value);
                (name, value)
            })
            .collect();
        self
    }

    fn cookies(mut self, cookies: Vec<BrowserCookie>) -> Self {
        self.cookies = cookies;
        self
    }

    fn allow_urls(
        mut self,
        allow_urls: Vec<bombadil_browser::match_pattern::MatchPattern>,
    ) -> Self {
        self.allow_urls = Some(allow_urls);
        self
    }

    /// Start at `file://{test_dir}/{name}/index.html` instead of over HTTP.
    fn file_origin(mut self) -> Self {
        self.file_origin = true;
        self
    }

    fn virtual_time_policy(
        mut self,
        virtual_time_policy: Option<VirtualTimePolicy>,
    ) -> Self {
        self.virtual_time_policy = virtual_time_policy;
        self
    }

    fn fixture_directory(name: &str) -> String {
        format!("{}/tests/{name}", env!("CARGO_MANIFEST_DIR"))
    }

    /// Run a named browser test with a given expectation.
    ///
    /// Spins up two web servers: one on a random port P, and one on port P + 1, in order to
    /// facitiliate multi-domain tests.
    ///
    /// The test starts at:
    ///
    ///     http://localhost:{P}/tests/{name}.
    ///
    /// Which means that every named test case directory should have an index.html file.
    fn run(self) {
        let Self {
            seed,
            name,
            expect,
            time_limit,
            state_interval_max,
            specification,
            grant_permissions,
            extra_headers,
            cookies,
            allow_urls,
            file_origin,
            blocks_hit_expected,
            instrumentation,
            requires_full_browser,
            screenshots,
            block_table_expected,
            screenshot_check,
            virtual_time_policy,
        } = self;
        setup();
        let _guard = acquire();
        log::info!("starting browser test");
        let test_dir = format!("{}/tests", env!("CARGO_MANIFEST_DIR"));

        async fn download_testfile() -> Response {
            let content = "test file contents";
            (
                StatusCode::OK,
                [
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"test-file\"",
                    ),
                    (header::CONTENT_TYPE, "application/octet-stream"),
                ],
                content,
            )
                .into_response()
        }

        async fn delay_handler(Path(millis): Path<u64>) -> Response {
            tokio::time::sleep(Duration::from_millis(millis)).await;
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html")],
                "<p>delayed</p>",
            )
                .into_response()
        }

        async fn redirect_to_port_handler(
            Path((port, path)): Path<(u16, String)>,
        ) -> Response {
            (
                StatusCode::FOUND,
                [
                    (
                        header::LOCATION,
                        format!("http://localhost:{port}/{path}"),
                    ),
                ],
            )
                .into_response()
        }

        async fn secret_handler(
            Path(path): Path<String>,
            headers: HeaderMap,
        ) -> Response {
            let authorized = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                == Some("Bearer bombadil");
            if !authorized {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            match path.as_str() {
                "app.js" => (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/javascript")],
                    "var el = document.createElement('div'); \
                     el.id = 'secret-loaded'; \
                     document.body.appendChild(el);",
                )
                    .into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        async fn sse_handler()
        -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
            let stream = stream::once(async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Event::default().data("hi!")
            })
            .chain(stream::repeat_with(|| Event::default().data("hi!")))
            .map(Ok)
            .throttle(Duration::from_secs(1));

            Sse::new(stream).keep_alive(
                axum::response::sse::KeepAlive::new()
                    .interval(Duration::from_secs(1))
                    .text("A message"),
            )
        }

        async fn ws_handler(upgrade: WebSocketUpgrade) -> Response {
            upgrade.on_upgrade(ws_conversation)
        }

        async fn ws_conversation(mut socket: WebSocket) {
            log::debug!("websocket client connected");
            if socket
                .send(Message::text("What's your name?: "))
                .await
                .is_err()
            {
                return;
            }
            while let Some(Ok(message)) = socket.recv().await {
                let Message::Text(text) = message else {
                    continue;
                };
                log::debug!("websocket client said: {text:?}");
                let reply = match text.strip_prefix("My name is ") {
                    Some(name) => format!("Nice to meet you {name}"),
                    None => "Sorry, I did not understand that".to_string(),
                };
                if socket.send(Message::text(reply)).await.is_err() {
                    return;
                }
            }
        }

        let downloads_directory = TempDir::new().unwrap();
        let downloads = downloads_directory.path().to_owned();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let port = runtime.block_on(async move {
            let fetched = Arc::new(AtomicBool::new(false));
            let app = Router::new()
                .route("/links", get(|| async {
                    axum::response::Html(r#"<a href="/links/missing">Broken link</a>"#)
                }))
                .route("/links/missing", get(|| async {
                    (StatusCode::NOT_FOUND, axum::response::Html("<title>Not found</title>"))
                }))
                .route("/precondition", get(|headers: HeaderMap| async move {
                    let failed = headers.get(header::IF_MATCH).is_some_and(|v| v == "\"old\"")
                        && headers.get(header::IF_UNMODIFIED_SINCE).is_some_and(|v| v == "Sun, 06 Nov 1994 08:49:37 GMT");
                    if failed {
                        (StatusCode::PRECONDITION_FAILED, axum::response::Html("<title>412</title>"))
                    } else {
                        (StatusCode::OK, axum::response::Html("<title>200</title>"))
                    }
                }))
                .route("/single", get(|| async { axum::response::Html("<script src='/once.js'></script>") }))
                .route("/brotli", get(|| async { axum::response::Html("<script src='/once.js?br'></script>") }))
                .route("/once.js", get(move |uri: axum::http::Uri| async move {
                    if fetched.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        return StatusCode::GONE.into_response();
                    }
                    if uri.query() == Some("br") {
                        return ([(header::CONTENT_ENCODING, "br"), (header::CONTENT_TYPE, "text/javascript")],
                            b"\x8b\x0d\x80window.compressed=\"decoded\";\x03".as_slice()).into_response();
                    }
                    ([(header::CONTENT_ENCODING, "gzip"), (header::CONTENT_TYPE, "text/javascript")],
                        include_bytes!("revalidate/compressed.js.gz").as_slice()).into_response()
                }))
                .route("/compressed.js", get(|| async {
                    ([(header::CONTENT_ENCODING, "gzip"), (header::CONTENT_TYPE, "text/javascript")],
                        include_bytes!("revalidate/compressed.js.gz").as_slice())
                }))
                .route("/revalidate.js", get(|headers: HeaderMap| async move {
                    if headers.contains_key(header::IF_NONE_MATCH) {
                        return StatusCode::NOT_MODIFIED.into_response();
                    }
                    ([(header::ETAG, "\"script\""), (header::CACHE_CONTROL, "no-cache"), (header::CONTENT_TYPE, "text/javascript")],
                        "document.querySelector('button').onclick = () => { if (window.compressed) { document.title = window.compressed; } };").into_response()
                }))
                .route("/test-file", get(download_testfile))
                .route("/downloaded", get(move || async move {
                    std::fs::read_dir(downloads).unwrap()
                        .flatten()
                        .find(|file| file.path().extension().is_none())
                        .and_then(|file| std::fs::read_to_string(file.path()).ok())
                        .filter(|contents| !contents.is_empty())
                        .ok_or(StatusCode::NOT_FOUND)
                }))
                .route("/delay/{millis}", get(delay_handler))
                .route("/secret/{*path}", get(secret_handler))
                .route(
                    "/redirect-to-port/{port}/{*path}",
                    get(redirect_to_port_handler),
                )
                .route("/sse", get(sse_handler))
                .route("/ws", get(ws_handler))
                .fallback_service(ServeDir::new(&test_dir));
            let (listener, listener_other, port) = loop {
                let listener =
                    tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let Some(other_port) = addr.port().checked_add(1) else {
                    continue;
                };
                let Ok(listener_other) = tokio::net::TcpListener::bind(
                    format!("127.0.0.1:{}", other_port),
                )
                .await
                else {
                    continue;
                };
                break (listener, listener_other, addr.port());
            };

            for listener in [listener, listener_other] {
                let app = app.clone();
                tokio::spawn(async move {
                    axum::serve(listener, app).await.unwrap();
                });
            }
            port
        });

        let origin = if file_origin {
            Url::from_file_path(format!(
                "{}/index.html",
                Self::fixture_directory(name)
            ))
            .unwrap()
        } else {
            Url::parse(&format!("http://localhost:{}/{}", port, name,)).unwrap()
        };

        let specification_file = specification.map(|source| {
            let mut file = NamedTempFile::with_suffix(".ts").unwrap();
            file.write_all(source.as_bytes()).unwrap();
            file
        });

        let allow_urls = allow_urls
            .unwrap_or(vec![MatchPattern::from_origin(&origin).unwrap()]);
        let browser_options = BrowserOptions {
            screenshots,
            create_target: true,
            emulation: Emulation {
                width: 800,
                height: 600,
                device_scale_factor: 1.0,
            },
            instrumentation,
            allow_urls: allow_urls.clone(),
            downloads_directory: downloads_directory.path().to_path_buf(),
            grant_permissions,
            extra_headers,
            cookies,
            // The screenshot check needs the page's clock to be the real one.
            virtual_time_policy: virtual_time_policy
                .filter(|_| screenshot_check.is_none()),
        };
        let test_start = SystemTime::now();

        type CollectedViolations =
            Arc<Mutex<Vec<bombadil::runner::PropertyViolation>>>;

        #[derive(Default, Clone)]
        struct ViolationsCollectingTraceWriter {
            violations: CollectedViolations,
            state_times: Arc<Mutex<Vec<SystemTime>>>,
            blocks_hit: Arc<Mutex<BTreeSet<u32>>>,
            screenshots: bool,
            screenshot_check: Option<ScreenshotCheck>,
            /// Whether each state's screenshot agrees with the extractor.
            screenshots_fresh: Arc<Mutex<Vec<bool>>>,
        }

        impl<S> TraceWriter<S> for ViolationsCollectingTraceWriter
        where
            S: InterfaceSession<
                    Action = BrowserAction,
                    ActionTemplate = BrowserActionTemplate,
                >,
            S::State: AsRef<CapturedState>,
        {
            fn write(
                &mut self,
                state: &S::State,
                snapshots: &[bombadil::specification::domain::Snapshot],
                violations: &[bombadil::runner::PropertyViolation],
                _actions_available: &bombadil::tree::Leaves<
                    '_,
                    BrowserActionTemplate,
                >,
                action_previous: Option<
                    &bombadil::model::Picked<BrowserAction>,
                >,
            ) -> anyhow::Result<()> {
                let captured = state.as_ref();
                assert_eq!(captured.screenshot.is_some(), self.screenshots);
                self.state_times
                    .lock()
                    .expect("failed to acquire lock for state times")
                    .push(SystemTime::now());
                self.violations
                    .lock()
                    .expect("failed to acquire lock for collected violations")
                    .extend_from_slice(violations);
                if let Some(check) = self.screenshot_check
                    && let Some(snapshot) = snapshots.iter().find(|snapshot| {
                        snapshot.name.as_deref() == Some(check.extractor)
                    })
                {
                    let expected = snapshot.value.as_bool().ok_or(anyhow!(
                        "extractor {} is not a boolean",
                        check.extractor
                    ))?;
                    let shown =
                        captured.screenshot.as_ref().unwrap().get()?.data.len()
                            > check.bytes;
                    self.screenshots_fresh
                        .lock()
                        .expect("failed to acquire lock for screenshots")
                        .push(shown == expected);
                }
                if action_previous.is_some() {
                    self.blocks_hit
                        .lock()
                        .expect("failed to acquire lock for blocks hit")
                        .extend(&captured.coverage.branches);
                }
                Ok(())
            }
        }

        let trace_writer = ViolationsCollectingTraceWriter {
            screenshots,
            screenshot_check,
            ..Default::default()
        };

        enum Outcome {
            Success,
            Error(anyhow::Error),
        }

        impl Display for Outcome {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Outcome::Success => write!(f, "success"),
                    Outcome::Error(error) => {
                        write!(f, "error: {:#}", error)
                    }
                }
            }
        }

        let mut strategy = TestStrategy {
            rng: rand::prelude::StdRng::seed_from_u64(seed),
            test_start: Some(Time::from_system_time(test_start)),
            deadline: None,
            mode: bombadil_browser::strategy::TestMode::RandomWalk,
            exit_on_violation: true,
            violations_count: 0,
            allow_urls,
            quiet: false,
        };

        let timeout = time_limit.map_or(Duration::from_secs(120), |limit| {
            (limit * 2).max(Duration::from_secs(60))
        });
        log::info!("starting runner with infrastructure safety timeout");
        let (result_tx, result_rx) = crossbeam_channel::bounded(1);
        let (blocks, new_blocks) = BlockRegistry::with_channel(None);
        let interrupted = Arc::new(AtomicBool::new(false));
        {
            let trace_writer = trace_writer.clone();
            let blocks = blocks.clone();
            let interrupted = interrupted.clone();
            thread::spawn(move || {
                let run_result = (|| -> anyhow::Result<TestResult> {
                    let module = specification_file.as_ref().map_or(
                        "@antithesishq/bombadil/browser/defaults",
                        |file| file.path().to_str().unwrap(),
                    );
                    let specification_bundle: Arc<str> =
                        Arc::from(bundle(".", module)?);
                    let verifier = Verifier::new(&specification_bundle)?;
                    if let Some(browser) = bidi_browser() {
                        let kind = match browser.as_str() {
                            "chromium" => BrowserKind::chromium(
                                chrome_variant(requires_full_browser),
                                true,
                            )?,
                            "firefox" => BrowserKind::firefox()?,
                            "ladybird" => BrowserKind::ladybird()?,
                            _ => panic!("unknown BiDi browser: {browser}"),
                        };
                        let connect_options =
                            ConnectOptions::Managed(launch::LaunchOptions {
                                kind,
                                width: browser_options.emulation.width,
                                height: browser_options.emulation.height,
                                headless: true,
                                browser_options: Vec::new(),
                            });
                        runner::launch(
                            BidiDriver {
                                origin,
                                options: browser_options,
                                connect_options,
                                blocks,
                                specification_bundle,
                            },
                            verifier,
                            &mut strategy,
                            trace_writer,
                            None,
                            interrupted,
                            time_limit,
                        )
                    } else {
                        let debugger_options = DebuggerOptions::Managed {
                            launch_options: LaunchOptions {
                                executable: chromium::locate::executable(
                                    chrome_variant(requires_full_browser),
                                )?,
                                headless: true,
                                no_sandbox: true,
                            },
                        };
                        runner::launch(
                            BrowserDriver {
                                origin,
                                browser_options,
                                debugger_options,
                                blocks,
                                specification_bundle,
                            },
                            verifier,
                            &mut strategy,
                            trace_writer,
                            None,
                            interrupted,
                            time_limit,
                        )
                    }
                })();
                let _ = result_tx.send((run_result, strategy.violations_count));
            });
        }
        let (run_result, violations_count) = match result_rx
            .recv_timeout(timeout)
        {
            Ok(result) => result,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                interrupted.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = result_rx.recv_timeout(Duration::from_secs(35));
                panic!("test hung for {timeout:?}");
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                panic!("runner thread panicked")
            }
        };

        let test_end = SystemTime::now();
        let state_interval_longest = {
            let state_times = trace_writer.state_times.lock().unwrap();
            state_times
                .is_empty()
                .then_some(test_start)
                .into_iter()
                .chain(state_times.iter().copied())
                .chain(std::iter::once(test_end))
                .collect::<Vec<_>>()
                .windows(2)
                .map(|pair| pair[1].duration_since(pair[0]).unwrap_or_default())
                .max()
                .unwrap_or_default()
        };

        let outcome = match run_result {
            Err(error) => Outcome::Error(error),
            Ok(TestResult {
                exit_reason: ExitReason::Stalled,
                ..
            }) => Outcome::Error(anyhow!("browser stalled")),
            Ok(_)
                if state_interval_max
                    .is_some_and(|max| state_interval_longest > max) =>
            {
                Outcome::Error(anyhow!(
                    "no new state for {:?}, the browser likely stalled",
                    state_interval_longest
                ))
            }
            Ok(result)
                if matches!(expect, Expect::Definite)
                    && violations_count == 0
                    && !matches!(
                        result.exit_reason,
                        ExitReason::AllDefinite
                    ) =>
            {
                Outcome::Error(anyhow!(
                    "property did not finish: {:?}",
                    result.exit_reason
                ))
            }
            Ok(_) if violations_count == 0 => Outcome::Success,
            Ok(_) => {
                let violations = trace_writer.violations.lock().unwrap();
                let violations: Vec<String> = violations
                    .iter()
                    .map(|violation| {
                        let markup =
                            markup::render_violation(&violation.to_schema());
                        let rendered = styled::markup_to_styled(
                            &markup,
                            Time::from_system_time(test_start),
                        );
                        format!("{}:\n{}\n\n", violation.name, rendered)
                    })
                    .collect();
                Outcome::Error(anyhow!(
                    "violations:\n\n{}",
                    violations.join("")
                ))
            }
        };

        {
            let blocks_hit = trace_writer.blocks_hit.lock().unwrap();
            let unregistered: Vec<u32> = blocks_hit
                .iter()
                .copied()
                .filter(|id| !blocks.contains(*id))
                .collect();
            assert!(
                unregistered.is_empty(),
                "blocks hit but not registered: {unregistered:?}"
            );
            assert!(
                !blocks_hit_expected || !blocks_hit.is_empty(),
                "no block hit after an action"
            );
        }

        if screenshot_check.is_some() {
            let fresh = trace_writer.screenshots_fresh.lock().unwrap();
            let stale = fresh.iter().filter(|fresh| !**fresh).count();
            let stale_max = match chrome_variant(requires_full_browser) {
                chromium::locate::ChromeVariant::HeadlessShell => 0.0,
                chromium::locate::ChromeVariant::Full => {
                    STALE_SCREENSHOTS_SCREENCAST_MAX
                }
            };
            log::info!("{stale} of {} screenshots stale", fresh.len());
            assert!(fresh.len() > 10, "too few states: {}", fresh.len());
            assert!(
                stale as f64 <= stale_max * fresh.len() as f64,
                "{stale} of {} screenshots are stale",
                fresh.len()
            );
        }

        if !block_table_expected.is_empty() {
            blocks.close();
            let mut table = Vec::new();
            instrumentation::write_blocks(new_blocks, &mut table).unwrap();
            let mut table: Vec<serde_json::Value> = table
                .split_inclusive(|&byte| byte == b'\n')
                .map(|line| {
                    let mut block: serde_json::Value =
                        serde_json::from_slice(line).unwrap();
                    block.as_object_mut().unwrap().remove("id");
                    block
                })
                .collect();
            table.sort_by_key(|block| {
                (block["line"].as_u64(), block["column"].as_u64())
            });
            assert_eq!(table, block_table_expected);
        }

        log::info!("checking outcome");
        match (outcome, expect) {
            (Outcome::Error(error), Expect::Error { substring }) => {
                if !error.to_string().contains(substring) {
                    panic!(
                        "expected error message {:?} not found in:\n\n{}\n\ntry reproducing by adding .seed({})",
                        substring, error, seed
                    );
                }
            }
            (Outcome::Success, Expect::Success | Expect::Definite) => {}
            (outcome, expect) => {
                panic!(
                    "{} but got {}\n\ntry reproducing by adding .seed({})",
                    expect, outcome, seed
                );
            }
        }
    }
}

#[test]
fn test_console_error() {
    BrowserIntegrationTest::new("console-error")
        .expect_error("oh no you pressed too much")
        .expect_blocks_hit()
        .run();
}

#[test]
fn test_console_error_stack_trace() {
    BrowserIntegrationTest::new("console-error")
        .expect_error("noErrorWithComponentAndCallStack")
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const console = extract((state) => state.console);

export const noErrorWithComponentAndCallStack = always(
  () =>
    !console.current.some(
      (entry) =>
        entry.args[0] ===
          "oh no you pressed too much\n    in Counter\n    in App" &&
        entry.stackTrace !== null &&
        entry.stackTrace[0]?.name === "reportTooMuch" &&
        entry.stackTrace[1]?.name === "onPress" &&
        entry.stackTrace[0].url.includes("/console-error") &&
        typeof entry.timestamp === "number",
    ),
);
"#,
        )
        .run();
}

#[test]
fn test_console_kept_across_navigation() {
    BrowserIntegrationTest::new("console-error-navigation")
        .expect_definite()
        .time_limit(Duration::from_secs(10))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
const messages = extract((state) => state.console.map((entry) => entry.args[0]).join());
export const kept = eventually(() => messages.current === "before,during");
"#,
        )
        .run();
}

#[test]
fn test_console_not_repeated_after_going_back() {
    // The BiDi driver reports the entries that a back/forward cache restore
    // replays.
    if bidi_browser().is_some() {
        return;
    }
    BrowserIntegrationTest::new("console-error-navigation")
        .expect_definite()
        .time_limit(Duration::from_secs(10))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { clicks, lastAction } from "@antithesishq/bombadil/browser/defaults/actions";
const left = extract((state) => state.window.location.pathname === "/delay/500");
const count = extract((state) => state.console.length);
export const leaveAndReturn = actions(() => {
  if (lastAction.current === null) return clicks.generate();
  return left.current ? ["Back"] : ["Wait"];
});
export const notRepeated = eventually(() => lastAction.current === "Back" && !left.current && count.current === 0);
"#,
        )
        .run();
}

#[test]
fn test_links() {
    BrowserIntegrationTest::new("links")
        .expect_error("404")
        .run();
}

#[test]
fn test_uncaught_exception() {
    BrowserIntegrationTest::new("uncaught-exception")
        .expect_error("oh no you pressed too much")
        .run();
}

#[test]
fn test_unhandled_promise_rejection() {
    BrowserIntegrationTest::new("unhandled-promise-rejection")
        .specification(r#"
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
export { noUnhandledPromiseRejections } from "@antithesishq/bombadil/browser/defaults/properties";
"#)
        .expect_error("oh no you pressed too much")
        .run();
}

#[test]
fn test_rejection_without_string_conversion() {
    BrowserIntegrationTest::new("rejection-object")
        .expect_definite()
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { clicks, lastAction } from "@antithesishq/bombadil/browser/defaults/actions";
export const reject = actions(() => lastAction.current === null ? clicks.generate() : ["Wait"]);
const seen = [];
const errors = extract(s => {
  seen.push(...s.errors.uncaughtExceptions);
  return seen;
});
export const originalOnly = eventually(() => errors.current.length === 1 &&
  errors.current[0].text === "Uncaught (in promise)");
"#,
        )
        .run();
}

#[test]
fn test_mixed_exceptions() {
    BrowserIntegrationTest::new("mixed-exceptions")
        .expect_definite()
        .specification(r#"
import { next } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
const errors = extract(s => s.errors.uncaughtExceptions);
export const classified = next(() => errors.current.length === 2 &&
  errors.current.some(e => e.text === "Uncaught" && e.remote_object.description.includes("Error: sync")) &&
  errors.current.some(e => e.text === "Uncaught (in promise)" && e.remote_object.description.includes("Error: async")));
"#).run();
}

#[test]
fn test_other_domain() {
    BrowserIntegrationTest::new("other-domain")
        .allow_urls(vec![MatchPattern::parse("http://localhost:*/*").unwrap()])
        .expect_definite()
        .specification(r#"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
const page = extract(s => s.document.title);
export const crossed = eventually(() => page.current === "Other Domain, Page A");
"#)
        .time_limit(Duration::from_secs(5))
        .run();
}

#[test]
fn test_frame_input() {
    BrowserIntegrationTest::new("frame-input")
        .expect_definite()
        .time_limit(Duration::from_secs(10))
        .specification(r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
const field = extract(({ document }) => {
  const frame = document.querySelector("iframe").contentDocument;
  return [frame.querySelector("input").value, frame.title];
});
export const edit = actions(() => field.current[0] === ""
  ? [{ TypeText: { text: { CharSet: [{ Literal: "abc" }] } } }]
  : [{ PressKey: { code: 13 } }]);
export const entered = eventually(() => field.current[0] === "abc" && field.current[1] === "Enter");
"#).run();
}

#[test]
fn test_capture_after_title_change() {
    if bidi_browser().is_none() {
        return;
    }
    BrowserIntegrationTest::new("capture")
        .expect_definite()
        .specification(
            r#"
import { now, next } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
const title = extract(s => s.navigationHistory.current.title);
export const initial = now(() => title.current === "Before");
export const updated = next(() => title.current === "After");
"#,
        )
        .run();
}

#[test]
fn test_request_preconditions() {
    BrowserIntegrationTest::new("precondition")
        .expect_definite()
        .extra_headers(HashMap::from([
            ("If-Match".into(), "\"old\"".into()),
            (
                "If-Unmodified-Since".into(),
                "Sun, 06 Nov 1994 08:49:37 GMT".into(),
            ),
        ]))
        .specification(
            r#"
import { now } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
const title = extract(s => s.document.title);
export const conditional = now(() => title.current === "412");
"#,
        )
        .run();
}

#[test]
fn test_single_compressed_request() {
    for page in ["single", "brotli"] {
        BrowserIntegrationTest::new(page)
            .expect_definite()
            .specification(
                r#"
import { now } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
const value = extract(s => s.window.compressed ?? null);
export const executed = now(() => value.current === "decoded");
"#,
            )
            .run();
    }
}

#[test]
fn test_external_scripts_after_reload() {
    BrowserIntegrationTest::new("revalidate")
        .expect_definite()
        .expect_blocks_hit()
        .time_limit(Duration::from_secs(10))
        .specification(r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { clicks, lastAction } from "@antithesishq/bombadil/browser/defaults/actions";
const title = extract(s => s.document.title);
export const reloadThenClick = actions(() => lastAction.current === null ? ["Reload"] : clicks.generate());
export const ran = eventually(() => title.current === "decoded");
"#).run();
}

#[test]
fn test_other_domain_document_is_never_loaded() {
    BrowserIntegrationTest::new("other-domain")
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { always } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks, back } from "@antithesishq/bombadil/browser/defaults/actions";

const title = extract((state) => state.document.title);

export const staysOffOtherDomain = always(
  () => !title.current.startsWith("Other Domain")
);
"##,
        )
        .run();
}

#[test]
fn test_outside_allow_url_script_and_frame_load_uninstrumented() {
    BrowserIntegrationTest::new("outside-allow-url")
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const outputs = extract((state) =>
  ["own", "other", "frame"].map(
    (id) => state.document.getElementById(id)?.textContent ?? ""
  ).join(", ")
);

export const loaded = eventually(
  () => outputs.current === "instrumented, as served, frame loaded"
).within(3, "seconds");
"##,
        )
        .run();
}

#[test]
fn test_navigation_outside_allow_url_is_blocked() {
    BrowserIntegrationTest::new("blocked-navigation")
        .time_limit(Duration::from_secs(10))
        .specification(
            r##"
import { always, eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks, back } from "@antithesishq/bombadil/browser/defaults/actions";

const title = extract((state) => state.document.title);

const attempts = extract(
  (state) => state.document.getElementById("attempts")?.textContent ?? ""
);

export const neverOutside = always(() => title.current !== "Outside");

export const returnsFromEveryAttempt = eventually(
  () => attempts.current === "auto, redirect, scripted"
).within(8, "seconds");
"##,
        )
        .run();
}

#[test]
fn test_file_origin_script() {
    check_increment_script(
        BrowserIntegrationTest::new("file-origin-script").file_origin(),
    );
}

#[test]
fn test_blocks_resolve_through_the_source_map_of_their_script() {
    BrowserIntegrationTest::new("source-map")
        .time_limit(Duration::from_secs(5))
        .expect_blocks_hit()
        .expect_block_table(vec![
            serde_json::json!({
                "script": "/source-map/app.js",
                "function": "label",
                "line": 1,
                "column": 43,
                "source": "node_modules/label/index.js",
                "source_line": 1,
                "vendor": true,
            }),
            serde_json::json!({
                "script": "/source-map/app.js",
                "function": "label",
                "line": 1,
                "column": 54,
                "source": "node_modules/label/index.js",
                "source_line": 1,
                "vendor": true,
            }),
            serde_json::json!({
                "script": "/source-map/app.js",
                "function": "<top>",
                "line": 2,
                "column": 95,
                "source": "src/app.ts",
                "source_line": 1,
            }),
            serde_json::json!({
                "script": "/source-map/app.js",
                "function": "<top>",
                "line": 2,
                "column": 110,
                "source": "src/app.ts",
                "source_line": 1,
            }),
        ])
        .run();
}

#[test]
fn test_action_within_iframe() {
    BrowserIntegrationTest::new("action-within-iframe")
        .expect_definite()
        .specification(r#"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
const text = extract(s => s.document.querySelector("iframe").contentDocument.querySelector("button").textContent);
export const clicked = eventually(() => text.current === "Click me (1)");
"#)
        .time_limit(Duration::from_secs(5))
        .run();
}

#[test]
fn test_no_action_available() {
    BrowserIntegrationTest::new("no-action-available")
        .expect_error("no actions available")
        .run();
}

#[test]
fn test_back_from_non_html() {
    BrowserIntegrationTest::new("back-from-non-html")
        .expect_definite()
        .time_limit(Duration::from_secs(30))
        .specification(
            r#"
import { now, next, eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks, back } from "@antithesishq/bombadil/browser/defaults/actions";

const contentType = extract((state) => state.document.contentType);

export const navigatesBackFromNonHtml = eventually(
  now(() => contentType.current === "text/html")
    .and(next(
      now(() => contentType.current !== "text/html")
        .and(next(
          now(() => contentType.current === "text/html")
        ))
    ))
).within(20, "seconds");
"#,
        )
        .run();
}

#[test]
fn test_random_text_input() {
    BrowserIntegrationTest::new("random-text-input")
        .expect_definite()
        .specification(
            r#"
import { now, eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks, inputs } from "@antithesishq/bombadil/browser/defaults/actions";

const inputValue = extract((state) => {
  const input = state.document.querySelector("\#text-input");
  return input ? input.value : "";
});

export const inputEventuallyHasText = eventually(
  () => inputValue.current.length > 0
).within(10, "seconds");
"#,
        )
        .run();
}

#[test]
fn test_lone_surrogate() {
    // The run only ends, in the expected violation, once the halves in the
    // page and of the typed text have all been read as U+FFFD.
    BrowserIntegrationTest::new("lone-surrogate")
        .expect_error("halvesNeverAllReplaced")
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

export const emoji = actions(() => [
  { TypeText: { text: { CharSet: [{ Range: [0x1f600, 0x1f64f] }] } } },
]);

const halves = extract((state) => {
  const value = state.document.querySelector("\#text-input").value;
  return [
    state.document.querySelector("\#half").textContent,
    value.slice(0, 1),
    value.slice(-1),
  ];
});

const replacement = String.fromCharCode(0xfffd);

export const halvesNeverAllReplaced = always(
  () => !halves.current.every((half) => half === replacement),
);
"#,
        )
        .run();
}

#[test]
fn test_lone_surrogate_in_specification() {
    // The violation needs a half typed and a half parsed, both as U+FFFD.
    BrowserIntegrationTest::new("lone-surrogate")
        .expect_error("halvesNeverBothReplaced")
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

const half = String.fromCodePoint(0x1f600).slice(0, 1);

export const typeHalf = actions(() => [
  { TypeText: { text: { CharSet: [{ Literal: "A" + half }] } } },
]);

const serialised = extract((state) =>
  JSON.stringify(state.document.querySelector("\#half").textContent),
);

const typed = extract(
  (state) => state.document.querySelector("\#text-input").value,
);

const replacement = String.fromCharCode(0xfffd);

export const halvesNeverBothReplaced = always(
  () =>
    !(
      JSON.parse(serialised.current) === replacement &&
      typed.current.startsWith("A" + replacement)
    ),
);
"#,
        )
        .run();
}

#[test]
fn test_textarea_backspace() {
    BrowserIntegrationTest::new("textarea-backspace")
        .expect_definite()
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

export const backspaces = actions(() => [{ PressKey: { code: 8 } }]);

const editorValue = extract((state) => {
  const editor = state.document.querySelector("\#editor");
  return editor ? editor.value : "";
});

export const editorEventuallyEmpty = eventually(
  () => editorValue.current === ""
).within(10, "seconds");
"#,
        )
        .run();
}

#[test]
fn test_key_caps_lock() {
    let test = BrowserIntegrationTest::new("key-modifiers")
        .time_limit(Duration::from_secs(5))
        .specification(r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
export const press = actions(() => [{ PressKey: { code: 20 } }]);
const keys = extract(s => s.document.getElementById("keys").textContent);
export const received = eventually(() => keys.current.includes("CapsLock|CapsLock"));
"#);
    if bidi_browser().as_deref() == Some("firefox") {
        test.expect_error(
            "driver error: cannot press CapsLock (code 20) without CDP",
        )
        .run();
    } else {
        test.expect_definite().run();
    }
}

#[test]
fn test_key_unknown_code() {
    if bidi_browser().is_none() {
        return;
    }
    BrowserIntegrationTest::new("key-modifiers")
        .time_limit(Duration::from_secs(5))
        .expect_error("driver error: unknown key code 255")
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { actions } from "@antithesishq/bombadil/browser";
export const press = actions(() => [{ PressKey: { code: 255, ctrl: true } }]);
export const keepGoing = always(() => true);
"#,
        )
        .run();
}

#[test]
fn test_key_modifiers() {
    BrowserIntegrationTest::new("key-modifiers")
        .time_limit(Duration::from_secs(5))
        .specification(
            r#"
import { always, eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

export const shortcuts = actions(() => [
  { PressKey: { code: 77, shift: true } },
  { PressKey: { code: 75, meta: true } },
  { PressKey: { code: 74, ctrl: true } },
  { PressKey: { code: 76, alt: true } },
  { PressKey: { code: 49, shift: true } },
]);

const keys = extract(
  (state) => state.document.getElementById("keys")?.textContent ?? ""
);
const text = extract(
  (state) => state.document.getElementById("editor")?.value ?? ""
);

export const modifiedKeysReachThePage = eventually(() => {
  const lines = keys.current.split("\n");
  return (
    lines.includes("Shift+M|KeyM") &&
    lines.includes("Meta+k|KeyK") &&
    lines.includes("Ctrl+j|KeyJ") &&
    lines.includes("Alt+l|KeyL") &&
    lines.includes("Shift+!|Digit1") &&
    lines.includes("press:!") &&
    text.current.includes("M") &&
    text.current.includes("!")
  );
}).within(4, "seconds");

export const shortcutsTypeNoText = always(
  () => !/[kjl]/.test(text.current) && !/press:[kjl]/.test(keys.current)
);
"#,
        )
        .run();
}

#[test]
fn test_key_without_modifiers() {
    BrowserIntegrationTest::new("key-modifiers")
        .time_limit(Duration::from_secs(5))
        .specification(
            r#"
import { always, eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

export const plainKeys = actions(() => [
  { PressKey: { code: 75 } },
  { PressKey: { code: 49 } },
]);

const keys = extract(
  (state) => state.document.getElementById("keys")?.textContent ?? ""
);
const text = extract(
  (state) => state.document.getElementById("editor")?.value ?? ""
);

export const plainKeysTypeText = eventually(() => {
  const lines = keys.current.split("\n");
  return (
    lines.includes("k|KeyK") &&
    lines.includes("1|Digit1") &&
    lines.includes("press:k") &&
    lines.includes("press:1") &&
    text.current.includes("k") &&
    text.current.includes("1")
  );
}).within(4, "seconds");

export const noModifiersHeld = always(
  () => !/(Ctrl|Alt|Shift|Meta)\+/.test(keys.current)
);
"#,
        )
        .run();
}

#[test]
fn test_counter_state_machine() {
    BrowserIntegrationTest::new("counter-state-machine")
        .time_limit(Duration::from_secs(3))
        .specification(
            r#"
import { now, next, always, eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const counterValue = extract((state) => {
  const element = state.document.body.querySelector("\#counter");
  return parseInt(element?.textContent ?? "0", 10);
});

const unchanged = now(() => {
  const current = counterValue.current;
  return next(() => counterValue.current === current);
});

const increment = now(() => {
  const current = counterValue.current;
  return next(() => counterValue.current === current + 1);
});

const decrement = now(() => {
  const current = counterValue.current;
  return next(() => counterValue.current === current - 1);
});

export const counterStateMachine = always(unchanged.or(increment).or(decrement));
export const changes = eventually(() => counterValue.current !== 0).within(2, "seconds");
"#,
        )
        .run();
}

#[test]
fn test_scroll_settles_before_next_state() {
    BrowserIntegrationTest::new("scroll-race")
        .time_limit(Duration::from_secs(2))
        .specification(
            r#"
import { now, next, always } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { lastAction } from "@antithesishq/bombadil/browser/defaults/actions";

const scrollY = extract((state) => state.window.scrollY);
const innerHeight = extract((state) => state.window.innerHeight);
const maxScrollY = extract(
  (state) =>
    (state.document.body?.scrollHeight ?? 0) - state.window.innerHeight,
);

// Only scroll down; wait once we've reached the bottom so the runner keeps
// evaluating the property until the time limit fires. This uses the
// deprecated `ScrollDown`, which becomes a `Scroll`.
export const scrollDown = actions(() => {
  const remaining = maxScrollY.current - scrollY.current;
  if (remaining < 1) return ["Wait"];
  return [
    {
      ScrollDown: {
        origin: { x: 400, y: innerHeight.current / 2 },
        distance: Math.min(innerHeight.current / 2, remaining),
      },
    },
  ];
});

// If the last action was a scroll, window.scrollY in the state that follows
// must be offset from the previous scrollY by exactly the scroll distance.
// If state is captured before the synthesized scroll gesture has finished,
// this property observes a partial scroll and fails.
//
// TODO: this should ideally be defined using an `until` operator when that
// is implemented, where the stop condition is "at end of document".
export const scrollSettlesBeforeNextState = always(() => {
  const previous = scrollY.current;
  return next(() => {
    const action = lastAction.current;
    if (!action || typeof action !== "object") return true;
    if (!("Scroll" in action)) return true;
    const expected = previous + action.Scroll.delta.y;
    return Math.abs(scrollY.current - expected) < 2;
  });
});
"#,
        )
        .run();
}

#[test]
fn test_screenshot_shows_state() {
    BrowserIntegrationTest::new("stale-screenshot")
        .time_limit(Duration::from_secs(5))
        .expect_fresh_screenshots("textShown", 20_000)
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const textShown = extract(
  (state) => !state.document.getElementById("text").hidden,
);

export const _actions = actions(() => clicks.generate());
export const ok = always(() => textShown.current || true);
"#,
        )
        .run();
}

#[test]
fn test_resource_leak_detected() {
    BrowserIntegrationTest::new("resource-leak")
        .time_limit(Duration::from_secs(8))
        .expect_error("noDomLeak")
        .specification(
            r#"
import { noResourceLeak } from "@antithesishq/bombadil/browser/extras/resources";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

export const noDomLeak = noResourceLeak({
  metric: "dom_nodes",
  growthLimit: 150,
  windowMillis: 1000,
});
"#,
        )
        .run();
}

#[test]
fn test_no_resource_leak() {
    BrowserIntegrationTest::new("no-resource-leak")
        .time_limit(Duration::from_secs(8))
        .specification(
            r#"
import { noResourceLeak } from "@antithesishq/bombadil/browser/extras/resources";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

export const noDomLeak = noResourceLeak({
  metric: "dom_nodes",
  growthLimit: 150,
  windowMillis: 1000,
});
"#,
        )
        .run();
}

#[test]
fn test_extractor_exception_stack_trace() {
    BrowserIntegrationTest::new("extractor-exception")
        .expect_error(if bidi_browser().as_deref() == Some("firefox") {
            "\nthrowingFunction@"
        } else {
            "\n    at throwingFunction"
        })
        .specification(
            r##"
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

function throwingFunction() {
  throw new Error("extractor stack trace test");
}

const bad = extract((state) => throwingFunction());
"##,
        )
        .run();
}

#[test]
fn test_wait_action() {
    BrowserIntegrationTest::new("wait-action")
        .time_limit(Duration::from_secs(3))
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

export const waits = actions(() => ["Wait"]);

const counterValue = extract((state) => {
  const element = state.document.body.querySelector("\#counter");
  return parseInt(element?.textContent ?? "0", 10);
});

export const counterNeverChanges = always(() => counterValue.current === 0);
"#,
        )
        .run();
}

#[test]
fn test_double_click() {
    BrowserIntegrationTest::new("double-click")
        .no_screenshots()
        .expect_definite()
        .time_limit(Duration::from_secs(5))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract, getFingerprint } from "@antithesishq/bombadil/browser";

const counterValue = extract((state) => {
  const element = state.document.body.querySelector("\#counter");
  return parseInt(element?.textContent ?? "0", 10);
});

const target = extract((state) => {
  const button = state.document.getElementById("double-click-target");
  const { x, y, width, height } = button.getBoundingClientRect();
  return { fingerprint: getFingerprint(button), point: { x: x + width / 2, y: y + height / 2 } };
});

export const doubleClicks = actions(() => [
  {
    DoubleClick: {
      ...target.current,
      delayMillis: 100,
    },
  },
]);

export const counterIncreases = eventually(() => counterValue.current > 0);
"#,
        )
        .run();
}

#[test]
fn test_hover() {
    BrowserIntegrationTest::new("hover")
        .time_limit(Duration::from_secs(5))
        .expect_error("menuOpensOnlyAfterPress")
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract, getFingerprint } from "@antithesishq/bombadil/browser";

const menuOpen = extract((state) => {
  return !state.document.getElementById("menu").hidden;
});

const pressCount = extract((state) => {
  const element = state.document.getElementById("presses");
  return parseInt(element?.textContent ?? "0", 10);
});

const target = extract((state) => {
  const element = state.document.getElementById("hover-target");
  const rect = element.getBoundingClientRect();
  return {
    fingerprint: getFingerprint(element),
    point: {
      x: rect.left + rect.width / 2,
      y: rect.top + rect.height / 2,
    },
  };
});

export const hovers = actions(() => [{ Hover: target.current }]);

// Violated only by a hover that opens the menu and presses nothing.
export const menuOpensOnlyAfterPress = always(
  () => !menuOpen.current || pressCount.current > 0,
);
"#,
        )
        .run();
}

#[test]
fn test_hover_default() {
    BrowserIntegrationTest::new("hover-default")
        .time_limit(Duration::from_secs(5))
        .expect_error("itemsStayHidden")
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { hovers } from "@antithesishq/bombadil/browser/defaults/actions";

const itemsShown = extract((state) => {
  const items = state.document.getElementById("items");
  return items !== null && state.window.getComputedStyle(items).display !== "none";
});

export const itemsStayHidden = always(() => !itemsShown.current);
"#,
        )
        .run();
}

#[test]
fn test_extractor_guard() {
    BrowserIntegrationTest::new("extractor-guard")
        .expect_error("Cannot access cell.current from within an extractor")
        .specification(
            r##"
import { actions, extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

// First extractor
const foo = extract((state) => state.document.title);

// Second extractor tries to access the first - this should fail
const bar = extract((state) => foo.current);
"##,
        )
        .run();
}

#[test]
fn test_module_script() {
    BrowserIntegrationTest::new("module-script")
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { now } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const outputText = extract((state) => {
  const output = state.document.querySelector("#output");
  return output ? output.textContent : "";
});

export const moduleLoaded = now(() => {
  return outputText.current === "ES module loaded successfully";
});
"##,
        )
        .run();
}

#[test]
fn test_snapshot_references_in_violation() {
    BrowserIntegrationTest::new("snapshot-references")
        .expect_error("pageValue =")
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const pageValue = extract((state) => {
  return parseInt(
    state.document.querySelector("\#value")?.textContent ?? "0", 10
  );
});

export const valueShouldStayZero = always(
  () => pageValue.current === 0
);
"#,
        )
        .run();
}

#[test]
fn test_module_script_external() {
    BrowserIntegrationTest::new("module-script-external")
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { now } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const outputText = extract((state) => {
  const output = state.document.querySelector("#output");
  return output ? output.textContent : "";
});

export const moduleLoaded = now(() => {
  return outputText.current === "External ES module loaded successfully";
});
"##,
        )
        .run();
}

#[test]
fn test_no_interception_without_instrumentation() {
    BrowserIntegrationTest::new("module-script-external")
        .instrumentation(InstrumentationConfig::none())
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { now } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

// Chromium reports an empty protocol for responses we fulfilled through
// interception, so a non-empty one means the response came from the network.
const protocols = extract((state) =>
  state.window.performance
    .getEntries()
    .filter(
      (entry) =>
        entry.entryType === "navigation" || entry.name.endsWith("/script.js"),
    )
    .map((entry) => entry.nextHopProtocol),
);

export const servedByNetwork = now(() => {
  return (
    protocols.current.length === 2 &&
    protocols.current.every((protocol) => protocol !== "")
  );
});
"##,
        )
        .run();
}

#[test]
fn test_service_worker() {
    check_increment_script(
        BrowserIntegrationTest::new("service-worker")
            // A worker that fetches during install never activates under
            // virtual time.
            .virtual_time_policy(None)
            // Only script.js has blocks, so a block hit means the page ran the
            // instrumented script and not the worker's cached copy.
            .instrumentation(InstrumentationConfig {
                instrument_files: true,
                instrument_inline: false,
            }),
    );
}

fn check_increment_script(test: BrowserIntegrationTest<'_>) {
    let test = if bidi_browser().as_deref() == Some("firefox") {
        test
    } else {
        test.expect_blocks_hit()
    };
    test.expect_definite()
        .time_limit(Duration::from_secs(10))
        .specification(
            r##"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const count = extract((state) =>
  Number(state.document.querySelector("#count")?.textContent)
);

export const scriptHandlesClicks = eventually(
  () => count.current > 0
).within(8, "seconds");
"##,
        )
        .run();
}

#[test]
fn test_time_limit() {
    BrowserIntegrationTest::new("time-limit")
        .time_limit(Duration::from_secs(5))
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
export const neverDone = always(() => true);
"#,
        )
        .run();
}

#[test]
fn test_file_download() {
    BrowserIntegrationTest::new("file-download")
        .expect_definite()
        .time_limit(Duration::from_secs(10))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { clicks, lastAction } from "@antithesishq/bombadil/browser/defaults/actions";

export const download = actions(() => lastAction.current === null ? clicks.generate() : ["Wait"]);
const contents = extract(s => s.document.title);
export const downloadCompletes = eventually(() => contents.current === "test file contents");
"#,
        )
        .run();
}

#[test]
fn test_file_picker() {
    let test_file = NamedTempFile::new().unwrap();
    std::fs::write(test_file.path(), b"test file content").unwrap();
    let file_path = test_file.path().display();

    let specification = format!(
        r#"
import {{ eventually }} from "@antithesishq/bombadil";
import {{ actions, extract, weighted }} from "@antithesishq/bombadil/browser";
export {{ clicks }} from "@antithesishq/bombadil/browser/defaults/actions";

const statusText = extract((state) => {{
  const status = state.document.querySelector("\#status");
  return status ? status.textContent : "";
}});

const fileIsSet = extract((state) => {{
  const input = state.document.querySelector("\#file-input");
  return input && input.files && input.files.length > 0;
}});

export const fileActions = actions(() => {{
  if (fileIsSet.current) return [];
  return [
    {{
      SetFileInputFiles: {{
        selector: "\#file-input",
        files: ["{file_path}"],
      }},
    }},
  ];
}});

export const fileUploaded = eventually(
  () => statusText.current === "you have uploaded a file"
).within(20, "seconds");
"#,
    );

    BrowserIntegrationTest::new("file-picker")
        .expect_definite()
        .time_limit(Duration::from_secs(30))
        .specification(&specification)
        .run();
}

#[test]
fn test_granted_permissions() {
    BrowserIntegrationTest::new("granted-permissions")
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { now } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const notificationPermission = extract((state) => {
  const element = state.document.querySelector("#notification-permission");
  return element ? element.textContent : "";
});

const geolocationPermission = extract((state) => {
  const element = state.document.querySelector("#geolocation-permission");
  return element ? element.textContent : "";
});

export const notificationsGranted = now(() => {
  return notificationPermission.current === "notifications: granted";
});

export const geolocationGranted = now(() => {
  return geolocationPermission.current === "geolocation: granted";
});
"##,
        )
        // chrome-headless-shell always reports notifications as denied.
        .requires_full_browser()
        .grant_permissions(vec![
            "notifications".to_string(),
            "geolocation".to_string(),
        ])
        .run();
}

#[test]
fn test_extra_headers() {
    BrowserIntegrationTest::new("fetch-headers")
        .expect_definite()
        .extra_headers(HashMap::from([(
            "Authorization".to_string(),
            "Bearer bombadil".to_string(),
        )]))
        .time_limit(Duration::from_secs(15))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const loaded = extract((state) => {
  return state.document.querySelector('#secret-loaded') !== null;
});

export const secretResourceLoaded = eventually(
  () => loaded.current === true
).within(10, "seconds");
"#,
        )
        .run();
}

#[test]
fn test_sse_message() {
    BrowserIntegrationTest::new("sse-message")
        .expect_definite()
        .time_limit(Duration::from_secs(15))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions,extract } from "@antithesishq/bombadil/browser";

export const waits = actions(() => ["Wait"]);

const sse_messages = extract((state) => {
  return Array.from(
    state.document.querySelectorAll('#sse-message>li')
  ).map((item) => item.textContent);
});

export const sseMessageReceived = eventually(
  () => sse_messages.current.includes("message: hi!")
).within(10, "seconds");
"#,
        )
        .run();
}

#[test]
fn test_ws_message() {
    BrowserIntegrationTest::new("ws-message")
        .expect_definite()
        .time_limit(Duration::from_secs(15))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

export const waits = actions(() => ["Wait"]);

const conversation = extract((state) => {
  const container = state.document.querySelector('#ws-conversation');
  const messages = Array.from(
    state.document.querySelectorAll('#ws-conversation>li')
  ).map((item) => item.textContent);
  return { name: container?.getAttribute("data-name") ?? null, messages };
});

export const greetedByName = eventually(() => {
  const { name, messages } = conversation.current;
  return name !== null && messages.includes(`server: Nice to meet you ${name}`);
}).within(10, "seconds");
"#,
        )
        .run();
}

#[test]
fn test_cookies() {
    BrowserIntegrationTest::new("fetch-headers")
        .expect_definite()
        .cookies(vec![BrowserCookie::parse("session=bombadil").unwrap()])
        .time_limit(Duration::from_secs(15))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const cookieSet = extract((state) => {
  return state.document.cookie.includes("session=bombadil");
});

export const sessionCookiePresent = eventually(
  () => cookieSet.current === true
).within(10, "seconds");
"#,
        )
        .run();
}

#[test]
fn test_cookie_domain() {
    BrowserIntegrationTest::new("cookie-domain")
        .expect_definite()
        .cookies(vec![
            BrowserCookie::parse("session=bombadil; Domain=localhost").unwrap(),
        ])
        .allow_urls(vec![MatchPattern::parse("http://localhost/*").unwrap()])
        .time_limit(Duration::from_secs(15))
        .specification(
            r##"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const cookieOk = extract((state) => {
  const el = state.document.querySelector("#cookie-ok");
  return el != null && (el as HTMLElement).offsetParent !== null;
});

export const sessionCookieOnOtherPort = eventually(
  () => cookieOk.current === true
).within(10, "seconds");
"##,
        )
        .run();
}

const SUBDOMAIN_ALLOW_URL_SPEC: &str = r##"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const onSubdomain = extract(
  (state) => state.window.location.hostname === "app.localhost"
);

export const subdomainActions = actions(() => {
  if (onSubdomain.current) {
    return ["Wait"];
  }
  return clicks.generate();
});

const subdomainOk = extract((state) => {
  const el = state.document.querySelector("#subdomain-ok");
  return el != null && (el as HTMLElement).offsetParent !== null;
});

export const exploredSubdomain = eventually(
  () => subdomainOk.current === true
).within(10, "seconds");
"##;

const SUBDOMAIN_DISALLOWED_SPEC: &str = r##"
import { always } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const onSubdomain = extract(
  (state) => state.window.location.hostname === "app.localhost"
);

export const keepRunning = always(() => !onSubdomain.current);
"##;

#[test]
fn test_allow_url_subdomain() {
    BrowserIntegrationTest::new("subdomain-origin")
        .expect_definite()
        .allow_urls(vec![
            bombadil_browser::match_pattern::MatchPattern::parse(
                "*://*.localhost:*/*",
            )
            .unwrap(),
        ])
        .time_limit(Duration::from_secs(15))
        .specification(SUBDOMAIN_ALLOW_URL_SPEC)
        .run();
}

#[test]
fn test_allow_url_required_for_subdomain_wait() {
    BrowserIntegrationTest::new("subdomain-origin")
        .expect_error("no actions available")
        .time_limit(Duration::from_secs(15))
        .specification(SUBDOMAIN_DISALLOWED_SPEC)
        .run();
}

const FILE_ORIGIN_QUERY_SPEC: &str = r##"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const search = extract((state) => state.window.location.search);

export const reachesQueryRoute = eventually(
  () => search.current === "?page=2"
).within(10, "seconds");
"##;

const FILE_ORIGIN_SIBLING_SPEC: &str = r##"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const onSibling = extract(
  (state) => state.document.querySelector("#sibling-ok") != null
);

export const reachesSibling = eventually(
  () => onSibling.current === true
).within(10, "seconds");
"##;

const FILE_ORIGIN_KEEP_RUNNING_SPEC: &str = r##"
import { always } from "@antithesishq/bombadil";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

export const keepRunning = always(() => true);
"##;

#[test]
fn test_file_origin_allows_its_own_query_string() {
    BrowserIntegrationTest::new("file-origin-query")
        .expect_definite()
        .file_origin()
        .time_limit(Duration::from_secs(15))
        .specification(FILE_ORIGIN_QUERY_SPEC)
        .run();
}

#[test]
fn test_file_origin_excludes_sibling_files() {
    BrowserIntegrationTest::new("file-origin-sibling")
        .file_origin()
        .expect_error("no actions available")
        .time_limit(Duration::from_secs(15))
        .specification(FILE_ORIGIN_KEEP_RUNNING_SPEC)
        .run();
}

#[test]
fn test_allow_url_opens_up_the_file_directory() {
    let directory =
        BrowserIntegrationTest::fixture_directory("file-origin-sibling");
    BrowserIntegrationTest::new("file-origin-sibling")
        .expect_definite()
        .file_origin()
        .allow_urls(vec![
            MatchPattern::parse(&format!("file://{directory}/*")).unwrap(),
        ])
        .time_limit(Duration::from_secs(15))
        .specification(FILE_ORIGIN_SIBLING_SPEC)
        .run();
}

#[test]
fn test_confirm_dialog() {
    BrowserIntegrationTest::new("confirm-dialog")
        .time_limit(Duration::from_secs(5))
        .specification(
            r#"
import { now } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const message = extract((state) => {
  const element = state.document.querySelector("\#message");
  return element ? element.textContent : "";
});

export const dialogWasAccepted = now(
  () => message.current === "dialog accepted"
);
"#,
        )
        .run();
}

#[test]
fn test_disabled_clicks() {
    BrowserIntegrationTest::new("disabled-clicks")
        .expect_error("no actions available")
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

export const keepRunning = always(() => true);
"#,
        )
        .run();
}

#[test]
fn test_mouse_drag() {
    BrowserIntegrationTest::new("mouse-drag")
        .expect_definite()
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

const status = extract((state) => {
  const element = state.document.body.querySelector("#status");
  return element?.textContent ?? "";
});

export const drag = actions(() => [
  {
    MouseDrag: {
      from: { x: 100, y: 200 },
      to: { x: 400, y: 200 },
      steps: 5,
      delayMillis: 10,
    },
  },
]);

export const wasDragged = eventually(() => status.current === "dragged");
"##,
        )
        .run();
}

#[test]
fn test_set_viewport() {
    BrowserIntegrationTest::new("set-viewport")
        .expect_definite()
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

const size = extract((state) => {
  const element = state.document.body.querySelector("#size");
  return element?.textContent ?? "";
});

export const resize = actions(() => [
  { SetViewport: { width: 1024, height: 768 } },
]);

export const viewportApplied = eventually(() => size.current === "1024x768");
"##,
        )
        .run();
}

#[test]
fn test_media_queries() {
    let cross_origin = if bidi_browser().as_deref() == Some("firefox") {
        ""
    } else {
        r#"["(min-width: 1700px)", (width) => width >= 1700],"#
    };
    BrowserIntegrationTest::new("media-queries")
        .time_limit(Duration::from_secs(10))
        .specification(
            &r##"
import { always, eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
import {
  mediaQueriesActive,
  viewports,
} from "@antithesishq/bombadil/browser/defaults/actions";

export { viewports };

const queries: [string, (width: number) => boolean][] = [
  ["(min-width: 300px)", (width) => width >= 300],
  ["(400px <= width < 2000px)", (width) => width >= 400 && width < 2000],
  ["(min-width: 600px)", (width) => width >= 600],
  ["screen and (max-width: 600px)", (width) => width <= 600],
  ["(max-width: 899px)", (width) => width <= 899],
  ["(min-width: 75em)", (width) => width >= 1200],
  ["(width >= 1500px)", (width) => width >= 1500],
  CROSS_ORIGIN_QUERY
  ["(min-width: 1800px)", (width) => width >= 1800],
];

const widthInner = extract((state) => state.window.innerWidth);

export const activeQueriesFollowWidth = always(() => {
  const expected = queries
    .filter(([, matches]) => matches(widthInner.current))
    .map(([text]) => text)
    .sort();
  return JSON.stringify(mediaQueriesActive.current) === JSON.stringify(expected);
});

export const reachesLargestQuery = eventually(() =>
  mediaQueriesActive.current.includes("(min-width: 1800px)"),
);
"##.replace("CROSS_ORIGIN_QUERY", cross_origin),
        )
        .run();
}

#[test]
fn test_custom_element_slot() {
    BrowserIntegrationTest::new("custom-element-slot")
        .expect_definite()
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const isDone = extract((state) => {
  const element = state.document.getElementById("result");
  return element?.textContent === "Done";
});

export const eventuallyDone = eventually(() => isDone.current);
"##,
        )
        .run();
}

#[test]
fn test_custom_action() {
    BrowserIntegrationTest::new("custom-action")
        .expect_definite()
        .time_limit(Duration::from_secs(10))
        .specification(
            r##"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract, registerCustomAction } from "@antithesishq/bombadil/browser";

const counter = extract((state) => {
  const element = state.document.getElementById("counter");
  return parseInt(element?.textContent ?? "0", 10);
});

const result = extract((state) => {
  const element = state.document.getElementById("result");
  return element?.textContent ?? "";
});

const multiplyCounter = registerCustomAction(
  "multiplyCounter",
  async (_window, _document, factor: number, ignore: bool) => {
    const resultElement = document.getElementById("result");
    if (resultElement && !ignore) {
      resultElement.textContent = (counter.current * factor).toString();
    }
  });

export const _actions = actions(() => {
  if (result.current === "") {
    return [multiplyCounter(2, false)];
  }
  return ["Wait"];
});

export const counterDoubled = eventually(() =>
  result.current === "10"
).within(5, "seconds");
"##,
        )
        .run();
}

#[test]
fn test_back_forward() {
    BrowserIntegrationTest::new("back-forward")
        .expect_definite()
        .time_limit(Duration::from_secs(5))
        .specification(
            r##"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { clicks, back, forward, lastAction } from "@antithesishq/bombadil/browser/defaults/actions";

const other = extract(s => s.window.location.pathname.endsWith("/other.html"));
export const _actions = actions(() => {
  if (lastAction.current === null) return clicks.generate();
  return other.current ? back.generate() : forward.generate();
});

export const eventuallyDone = eventually(() => lastAction.current === "Forward" && other.current);
"##,
        )
        .run();
}

#[test]
fn test_frame_history() {
    BrowserIntegrationTest::new("frame-history")
        .expect_definite()
        .time_limit(Duration::from_secs(5))
        .specification(r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { clicks, lastAction } from "@antithesishq/bombadil/browser/defaults/actions";
const path = extract(s => s.window.frames[0].location.pathname);
export const navigate = actions(() => {
  if (lastAction.current === null) return clicks.generate();
  if (lastAction.current === "Back") return path.current.endsWith("/child.html") ? ["Forward"] : [];
  return path.current.endsWith("/next.html") ? ["Back"] : [];
});
export const restored = eventually(() => lastAction.current === "Forward" && path.current.endsWith("/next.html"));
"#)
        .run();
}

#[test]
fn test_back_forward_cache() {
    BrowserIntegrationTest::new("back-forward")
        .expect_definite()
        .time_limit(Duration::from_secs(10))
        .state_interval_max(Duration::from_secs(5))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";
import { clicks, back, lastAction } from "@antithesishq/bombadil/browser/defaults/actions";
const home = extract(s => s.document.querySelector("a") !== null);
export const navigate = actions(() => home.current ? clicks.generate() : back.generate());
export const restored = eventually(() => lastAction.current === "Back" && home.current);
"#,
        )
        .run();
}

#[test]
fn test_opens_tabs() {
    BrowserIntegrationTest::new("opens-tabs")
        .expect_definite()
        .state_interval_max(Duration::from_secs(5))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const count = extract((state) =>
  parseInt(state.document.querySelector("\#counter").textContent, 10)
);

// Each click opens a popup or a new tab. The driven page must stay in front.
export const keepsGoing = eventually(() => count.current >= 10).within(
  20,
  "seconds"
);
"#,
        )
        .run();
}

#[test]
fn test_debugger_in_handler() {
    if bidi_browser().is_some() {
        return;
    }
    BrowserIntegrationTest::new("debugger-in-handler")
        .state_interval_max(Duration::from_secs(5))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";

const count = extract((state) =>
  parseInt(state.document.querySelector("\#counter").textContent, 10)
);

// Each click pauses with a `debugger;` statement. We expect the browser driver to resume and
// continue.
export const handlerCompletes = eventually(() => count.current >= 3).within(
  10,
  "seconds"
);
"#,
        )
        .run();
}

#[test]
fn test_load_while_paused() {
    if bidi_browser().is_some() {
        return;
    }
    BrowserIntegrationTest::new("load-while-paused")
        .time_limit(Duration::from_secs(30))
        .state_interval_max(Duration::from_secs(10))
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract } from "@antithesishq/bombadil/browser";

const complete = extract((state) => state.document.readyState === "complete");

// Every full load is a chance for load events to arrive while paused.
export const reloads = actions(() => (complete.current ? ["Reload"] : ["Wait"]));

// Keeps the page paused for longer.
export const slow = always(() => {
  const start = Date.now();
  while (Date.now() - start < 100) {}
  return true;
});
"#,
        )
        .run();
}

#[test]
fn test_recovers_from_blocked_main_thread() {
    // The page blocks its main thread for longer than a CDP command's
    // timeout. The run must keep taking actions once it recovers, which
    // violates the property.
    BrowserIntegrationTest::new("blocked-main-thread")
        .time_limit(Duration::from_secs(30))
        .expect_error("stillBlocked")
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract, getFingerprint } from "@antithesishq/bombadil/browser";

const fingerprint = extract((state) =>
  getFingerprint(state.document.getElementById("target")),
);
const clicks = extract((state) =>
  Number(state.document.getElementById("clicks")?.textContent ?? "0"),
);

export const click = actions(() => [
  { Click: { fingerprint: fingerprint.current, point: { x: 400, y: 300 } } },
]);

export const stillBlocked = always(() => clicks.current < 3);
"#,
        )
        .run();
}

#[test]
fn test_hit_test() {
    BrowserIntegrationTest::new("hit-test")
        .expect_definite()
        .time_limit(Duration::from_secs(30))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
import { queryAll } from "@antithesishq/bombadil/browser/dom";
export { clicks, scroll } from "@antithesishq/bombadil/browser/defaults/actions";
const errors = extract(s => s.errors.uncaughtExceptions);

const TARGET_COUNT = 9;

const clicked = extract(
  (state) =>
    queryAll(state.document.body, "button, a").filter(
      (element) => element.textContent === "clicked",
    ).length,
);

export const targetsAreClicked = eventually(
  () => {
    if (errors.current.length) throw new Error(JSON.stringify(errors.current));
    return clicked.current === TARGET_COUNT;
  },
).within(27, "seconds");
"#,
        )
        .run();
}

#[test]
fn test_generated_ids() {
    BrowserIntegrationTest::new("generated-ids")
        .time_limit(Duration::from_secs(5))
        .specification(
            r#"
import { always } from "@antithesishq/bombadil";
import { actions, extract, getFingerprint } from "@antithesishq/bombadil/browser";

const ids = extract((state) =>
  Array.from(state.document.querySelectorAll("div")).map((element) => ({
    generated: element.classList.contains("generated"),
    attribute: element.id,
    fingerprint: getFingerprint(element).id,
  })),
);

export const reload = actions(() => ["Reload"]);

export const onlyGeneratedIdsAreDropped = always(
  () =>
    ids.current.length === 17 &&
    ids.current.every(({ generated, attribute, fingerprint }) =>
      generated ? fingerprint === null : fingerprint === attribute,
    ),
);
"#,
        )
        .run();
}

#[test]
fn test_inner_scroll() {
    BrowserIntegrationTest::new("inner-scroll")
        .time_limit(Duration::from_secs(30))
        .specification(
            r#"
import { eventually } from "@antithesishq/bombadil";
import { extract } from "@antithesishq/bombadil/browser";
import { queryAll } from "@antithesishq/bombadil/browser/dom";
export { clicks, scroll } from "@antithesishq/bombadil/browser/defaults/actions";

const TARGET_COUNT = 9;

const clicked = extract(
  (state) =>
    queryAll(state.document.body, "button").filter(
      (element) => element.textContent === "clicked",
    ).length,
);

export const targetsAreClicked = eventually(
  () => clicked.current === TARGET_COUNT,
).within(25, "seconds");
"#,
        )
        .run();
}

# Workflows

This section describes how to run tests and debug violations with Bombadil.
Each workflow is a building block in a composable set of tools for finding,
understanding, and fixing bugs in user interfaces.

## Reproducing violations

If Bombadil finds a bug in a project you're working on, you might want to
reproduce that test case when working on a bug fix. That is, have Bombadil
perform the same sequence of actions to reach the same state.

Use the `--reproduce` option and point it to the trace file of the
original test run:

::: browser
```bash
bombadil browser test --reproduce=my-test http://example.com
```
:::

::: terminal
```bash
bombadil terminal test --reproduce=my-test your-cli
```
:::

Reproductions are not guaranteed to succeed. If they diverge, Bombadil fails
with an error. For reproductions to succeed, it's important to use the same
options as in the original test. After a test run, Bombadil prints both the
`inspect` and `--reproduce` commands you can use.

## Shrinking violations

When Bombadil finds a violation, the trace leading up to it is often long and
full of actions that have nothing to do with the bug. The `shrink` command
takes such a trace and searches for a shorter one that still violates the
same property.

::: {.callout .callout-warning}
Shrinking is experimental. The command-line options and output format may
change between releases.
:::

::: browser
```bash
bombadil browser shrink --headless --trace my-test https://example.com
```
:::

::: terminal
```bash
bombadil terminal shrink --trace my-test your-cli
```
:::

It's important that the shrink invocation uses the same options as the original
`test` or `fuzz` invocation, just as when [reproducing violations][Reproducing violations].

Shrinking begins with a calibration phase that tries to assess the flakiness of
reproducing the violation. Calibration can be controlled with
`--calibration-runs` and `--confirmation-runs-max` if needed. At the end of
shrinking, you get a new trace file, configured with
`--output-path` and `--output-path-overwrite`, that can be
[reproduced][Reproducing violations] or [inspected][Inspecting test results].

Trace inputs are always files, never directories. For a single test or shrink,
`--output-path` names the actual trace file and accepts any filename; its parent
directory must already exist. Without it, Bombadil chooses a unique file in
system temp. For fuzz, the option is a file base: `run.bin` writes sibling files
`run-0.bin`, `run-1.bin`, and so on, without per-run directories. Browser downloads
use a separate temporary directory logged before the run and removed afterwards.
Shrinking permits a sibling output but rejects an input alias, including symbolic
links and hard links. Use `--output-path-overwrite` to replace an existing file.

## Inspecting test results

::: browser

When you've run a test and found one or more violations, you likely
want to understand what happened. The [inspect][bombadil browser inspect] tool
shows a single trace using an interactive web view.

```bash
bombadil browser inspect my-test
```

This command automatically opens the web page in your browser. You will see the
actions listed on the left, and timeline in the bottom, and in the main pane
the transition caused by the selected action. A transition shows state before
and state after. Along with screenshots, you see violations and all captured
snapshot values per state.

To look at a trace in the terminal instead, [bombadil trace] lists its states
with their actions, URLs and violations. With `--screenshots`, it also writes
each state's screenshot to a directory, named by the state's index:

```bash
bombadil trace my-test --screenshots my-test-screenshots
```

Pick states with `--state` (`--state 40..50` shows states 40 to 49), or print
one JSON object per state with `--json` to process the trace with tools like
`jq`. Running `--screenshots` again leaves the screenshots already written as
they are.

:::

::: terminal

When you've run a test and found one or more violations, you likely want to
understand what happened. The [bombadil trace] command shows a trace in the
terminal, one state at a time:

```bash
bombadil trace my-test --screen
```

Each state lists the action that led to it, the time since the first state,
and the properties it violated. With `--screen`, you also see the terminal
screen as the properties saw it. Pick states with `--state` (`--state 40..50`
shows states 40 to 49), keep the screen's colors with `--color`, or print one
JSON object per state with `--json` (with `--screen`, including the screen) to
process the trace with tools like `jq`.

:::

::: browser

## Running with WebDriver BiDi

::: {.callout .callout-warning}
This is experimental.
:::

By default, Bombadil uses the Chrome DevTools Protocol (CDP) to drive your
browser. This limits you to Chrome and Chromium.

With [WebDriver BiDi](https://w3c.github.io/webdriver-bidi/) you can also
test your application in Firefox and Ladybird. For example, to run a test in
Firefox:

```bash
bombadil bidi test --browser firefox https://example.com
```

You don't need to change your specification to use a different browser. To
run a test in Ladybird with your own specification:

```bash
bombadil bidi test --browser ladybird https://example.com my-spec.ts
```

If you leave out `--browser`, [bombadil bidi test] runs Chrome or Chromium.

Bombadil doesn't download browsers or WebDriver servers for you. Depending
on which browser you want to use, put the following executable on your `PATH`
or point the corresponding environment variable at it:

| Browser | Executable | Environment variable |
|---|---|---|
| Firefox | `firefox` | `FIREFOX` |
| Ladybird | `WebDriver` | `LADYBIRD_WEBDRIVER` |
| Chrome or Chromium | `chromedriver` | `CHROMEDRIVER` |

For Chrome and Chromium, make sure the version of ChromeDriver matches your
browser. You can point `CHROME` at the browser executable.

As with regular browser tests, you can [inspect the results][Inspecting test results]
and [reproduce violations][Reproducing violations]. Use the same browser and
options when reproducing a violation.

### Using an existing browser

If you'd prefer to start the browser yourself, use [bombadil bidi test-external].
For instance, start Firefox with remote debugging enabled:

```bash
firefox --remote-debugging-port=9222
```

Then, in another terminal, run:

```bash
bombadil bidi test-external \
  --remote ws://127.0.0.1:9222/session \
  --create-target \
  https://example.com
```

With `--create-target`, Bombadil opens a new tab and navigates to the URL
you supplied. Without it, Bombadil uses the first available tab.

You can also point `--remote` at a WebDriver server, such as
`http://127.0.0.1:9515` for ChromeDriver.

### Limitations

WebDriver BiDi support varies between browsers. In particular, there are a
few things to keep in mind:

* Some keyboard actions and inserting text into cross-origin iframes require CDP.
* Some resource usage metrics are only available in Chrome and Chromium.
* Ladybird doesn't currently support redirecting downloads.
* The BiDi driver doesn't yet support fuzzing campaigns or shrinking violations.

You may also run into problems when navigating back and forth between pages
containing iframes. In Firefox, history navigation can time out. In Ladybird,
taking a screenshot during navigation can fail.

In Chrome and Chromium, ChromeDriver can fail to take screenshots of pages
restored from the back/forward cache. You can work around this by disabling
the cache:

```bash
bombadil bidi test --browser-option=--disable-features=BackForwardCache https://example.com
```

If you don't need screenshots, you can instead use `--no-screenshots`.
You'll still get a trace to inspect, but without images of the states visited
during the test.

## Running with chrome-headless-shell

::: {.callout .callout-warning}
This is experimental.
:::

By default, Bombadil runs a regular Chrome or Chromium. For higher throughput
(up to 4x), consider using
[chrome-headless-shell](https://developer.chrome.com/docs/automation-and-testing/headless-chrome-shell)
instead:

```bash
bombadil browser test --chrome-variant headless-shell https://example.com
```

Bombadil does not download chrome-headless-shell for you. Put the
`chrome-headless-shell` executable on your `PATH`, or point the `CHROME`
environment variable at it.

You can get an executable using the following command:

```bash
npx @puppeteer/browsers install chrome-headless-shell@stable
```

As with other options, use the same `--chrome-variant` and executable when
[reproducing][Reproducing violations] or [shrinking][Shrinking violations] a
violation.

:::

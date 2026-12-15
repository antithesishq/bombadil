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

## Testing apps through external drivers

`bombadil external` (experimental) tests apps that Bombadil can't drive
itself, such as SwiftUI, Jetpack Compose or Flutter apps. You write a small
driver program that launches the app, reports its state as JSON, and
performs the actions Bombadil sends. Bombadil runs it as a child process:

```bash
bombadil external test --specification app.spec.ts -- ./my-driver
bombadil external fuzz --specification app.spec.ts --time-limit-fuzz 10m -- ./my-driver
bombadil external shrink --specification app.spec.ts --trace run.bin -- ./my-driver
```

Specifications import `extract` and `actions` from
`@antithesishq/bombadil/external`. Reproducing and shrinking work as for the
other drivers.

The driver protocol is described in
[`lib/bombadil-rpc/PROTOCOL.md`](https://github.com/antithesishq/bombadil/blob/main/lib/bombadil-rpc/PROTOCOL.md).
Version 0 has these limits:

- Each JSON message must fit in 16 MiB, and states nested deeper than about
  128 levels are rejected.
- Bombadil can't confirm that a driver read `terminate`: a driver that
  exits cleanly after its last state without reading it can still pass.
- Messages carry no request IDs, so a late reply to an earlier action
  can't be told apart from the reply to the current one.

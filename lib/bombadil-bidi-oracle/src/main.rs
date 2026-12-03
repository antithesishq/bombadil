//! Checks the BiDi driver against the browser (CDP) driver: both run the same
//! actions, drawn by hegel, against the same pages in Chromium, and must see
//! the same thing after every step.

use anyhow::{Result, bail};
use bombadil::driver::ActionTemplate;
use bombadil_bidi::driver::{BidiDriver, BidiSession};
use bombadil_bidi::launch::BrowserKind;
use bombadil_bidi_oracle::{Fixture, Side};
use bombadil_browser::chromium::locate::ChromeVariant;
use bombadil_browser::driver::{BrowserDriver, BrowserSession};
use clap::Parser;
use hegel::generators::integers;
use hegel::{HealthCheck, Hegel, Settings, TestCase};
use rand::SeedableRng;

/// Check the BiDi driver against the browser driver on Chromium
#[derive(Parser)]
struct Arguments {
    /// How many action sequences to try
    #[arg(long, default_value_t = 20)]
    cases: u64,
    /// The most actions in one sequence
    #[arg(long, default_value_t = 12)]
    steps_max: usize,
    /// Draw the same sequences as an earlier run with this seed
    #[arg(long)]
    seed: Option<u64>,
    /// Run only the failing sequence that an earlier run printed as
    /// `reproduce_failure("...")`
    #[arg(long, value_name = "BLOB")]
    reproduce: Option<String>,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn"),
    )
    .init();
    let arguments = Arguments::parse();

    let fixture = Fixture::serve()?;
    let cdp = fixture.cdp(ChromeVariant::Full)?;
    let bidi = fixture.bidi(BrowserKind::Chromium, ChromeVariant::Full)?;

    let oracle = Hegel::new(|tc: TestCase| {
        if let Err(error) = case(&tc, &cdp, &bidi, arguments.steps_max) {
            // Printed here too, as hegel only shows the final failure.
            eprintln!("\n{error:#}\n");
            panic!("{error:#}");
        }
    })
    .settings(
        Settings::new()
            // Every case drives two real browsers.
            .suppress_health_check([HealthCheck::TooSlow])
            .test_cases(arguments.cases)
            .seed(arguments.seed),
    );
    match arguments.reproduce {
        Some(blob) => oracle.reproduce_failure(blob).run(),
        None => oracle.run(),
    }
    println!("no disagreement in {} cases", arguments.cases);
    Ok(())
}

fn case(
    tc: &TestCase,
    cdp: &BrowserDriver,
    bidi: &BidiDriver,
    steps_max: usize,
) -> Result<()> {
    let mut cdp: Side<BrowserSession> = Side::start("cdp", cdp)?;
    let mut bidi: Side<BidiSession> = Side::start("bidi", bidi)?;
    let mut applied: Vec<String> = Vec::new();

    let steps = tc.draw(integers::<usize>().max_value(steps_max));
    for step in 0..=steps {
        let observation_cdp = cdp.observe()?;
        let observation_bidi = bidi.observe()?;
        log::debug!(
            "step {step}: {} with {} actions (cdp), {} with {} actions (bidi)",
            observation_cdp.url,
            observation_cdp.actions.len(),
            observation_bidi.url,
            observation_bidi.actions.len()
        );
        log::trace!("cdp: {:?}", observation_cdp.snapshots);
        log::trace!("bidi: {:?}", observation_bidi.snapshots);
        let differences = observation_cdp.differences(&observation_bidi);
        if !differences.is_empty() {
            bail!(
                "the drivers disagree after {step} action(s):\n{}\n\n{}",
                applied.join("\n"),
                differences.join("\n")
            );
        }
        let templates = &observation_cdp.actions;
        if step == steps || templates.is_empty() {
            break;
        }

        // Drawn as the model needs them: which of the actions on offer, and
        // the randomness for its details.
        let index = tc.draw(integers::<usize>().max_value(templates.len() - 1));
        let seed = tc.draw(integers::<u64>());
        let template = templates.values().nth(index).expect("in range");
        let action =
            template.generate(&mut rand::rngs::StdRng::seed_from_u64(seed));
        let rendered = format!("{action:?}");
        tc.note(&rendered);
        applied.push(rendered);

        cdp.apply(action.clone())?;
        bidi.apply(action)?;
    }

    Ok(())
}

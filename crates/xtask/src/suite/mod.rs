//! `cargo xtask suite`: the test suite under cargo-nextest, against its time limits
//! (docs/design/0.8.1-test-cycle.md).

mod runner;

use anyhow::{Result, bail};

#[derive(clap::Args)]
pub struct SuiteArgs {
    #[command(subcommand)]
    cmd: Option<SuiteCmd>,
}

#[derive(clap::Subcommand)]
enum SuiteCmd {
    /// Install the pinned test runner (cargo-nextest) into target/tools.
    Install,
}

pub fn run(a: &SuiteArgs) -> Result<()> {
    let root = crate::util::workspace_root();
    match a.cmd {
        Some(SuiteCmd::Install) => runner::install(&root),
        None => {
            bail!("the timed run arrives with the next change; for now: cargo xtask suite install")
        }
    }
}

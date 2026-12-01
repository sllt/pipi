use std::env;

use cargo_metadata::{semver::Version, MetadataCommand, Package};
use clap::{ArgAction::SetTrue, Parser, Subcommand};
use xtask::versions;

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run test on all Pipi resources
    Test {
        /// Test only Pipi as a library
        #[arg(short, long, action = SetTrue)]
        quick: bool,
    },
    /// Bump pipi-rs, pipi-gen, pipi-cli, and PIPI_VERSION consistently
    #[clap(alias = "bump-version")]
    Bump {
        #[arg(name = "VERSION")]
        new_version: Version,
        /// Skip interactive confirmation prompt
        #[arg(short, long, action = SetTrue)]
        yes: bool,
        /// Skip running pipi-new tests before bumping version files
        #[arg(long, action = SetTrue)]
        skip_tests: bool,
    },
}

fn main() -> eyre::Result<()> {
    let cli = Cli::parse();
    let project_dir = env::current_dir()?;
    println!("running in: {project_dir:?}");

    let res = match cli.command {
        Commands::Test { quick } => {
            let res = if quick {
                vec![xtask::ci::run(project_dir.as_path()).expect("test should have run")]
            } else {
                xtask::ci::all_resources(project_dir.as_path())?
            };
            println!("{}", xtask::out::print_ci_results(&res));
            xtask::CmdExit::ok()
        }
        Commands::Bump {
            new_version,
            yes,
            skip_tests,
        } => {
            let meta = MetadataCommand::new()
                .manifest_path("./Cargo.toml")
                .current_dir(&project_dir)
                .exec()
                .unwrap();
            let root: &Package = meta.root_package().unwrap();
            let confirmed = yes
                || xtask::prompt::confirmation(&format!(
                    "upgrading pipi version from {} to {}",
                    root.version, new_version,
                ))?;
            if confirmed {
                versions::bump_version(&new_version.to_string(), skip_tests)?;
            }
            xtask::CmdExit::ok()
        }
    };

    res.exit();
    Ok(())
}

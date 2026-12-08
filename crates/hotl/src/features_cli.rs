//! `hotl features [--md]` (0076): the feature-stage table. `--md` prints the
//! markdown the docs page embeds.

use crate::features::{markdown, FEATURES};

pub(crate) const USAGE: &str =
    "usage: hotl features [--md]\n  list feature switches and their stages; --md prints the docs table.";

pub(crate) fn features_main(args: &[String]) -> i32 {
    if let Some(bad) = args.iter().find(|a| *a != "--md") {
        eprintln!("hotl features: unknown argument `{bad}`\n{}", USAGE);
        return 2;
    }
    if !args.is_empty() {
        print!("{}", markdown());
        return 0;
    }
    for f in FEATURES {
        println!(
            "{:<12} {:<44} {:<7} {} — {}",
            f.stage.as_str(),
            f.switch.label(),
            f.since,
            f.name,
            f.summary
        );
    }
    0
}

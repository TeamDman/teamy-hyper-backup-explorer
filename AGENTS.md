Each subcommand must have its own directory module.
Each subcommand implementation must live in a new `{}_{}_{}_cli.rs` file that `mod.rs` re-exports to ensure fuzzy finders can find the file easily.

facet and facet-json must be used instead of serde and serde-json.

You MUST NOT use alternate $env:CARGO_TARGET_DIR values. If a build or something fails because a `.exe` is locked because the user has it open, you should run `.\stop.ps1` which will terminate the program so you may continue; we are in building phase, no important data will be lost.
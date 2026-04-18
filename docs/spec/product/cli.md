# CLI

This specification covers the current bootstrap command line behavior exposed by `teamy-hyper-backup-explorer`.

## Command Surface

cli[command.surface.core]
The CLI must expose the `cache` and `home` command groups and the `open` command.

cli[command.surface.open]
The `open` command must accept a path to a `SynologyHyperBackup.bkpi` file and open a read-only session for that backup.

cli[command.surface.open.repl]
When `open` is run interactively, it must start a line-oriented REPL.

cli[command.surface.open.status]
The initial `open` session must support a `status` command that renders metadata from the opened backup.

cli[command.surface.open.pwd]
The initial `open` session must support a `pwd` command that prints the current virtual path.

cli[command.surface.open.ls]
The initial `open` session must support an `ls` command that lists the current virtual directory from backup metadata.

cli[command.surface.open.cd]
The initial `open` session must support a `cd` command that changes the current virtual directory.

cli[command.surface.open.copy]
The initial `open` session must support a `copy` command that copies a file from the backup to a destination path outside the backup root.

cli[command.surface.open.help]
The initial `open` session must support a `help` command.

cli[command.surface.open.exit]
The initial `open` session must support `exit` and `quit` commands.

cli[command.surface.cache]
The `cache` command group must expose the `show`, `open`, and `clean` subcommands.

cli[command.surface.cache.show]
The `cache show` command must print the resolved cache directory.

cli[command.surface.cache.open]
The `cache open` command must open the resolved cache directory in the platform file manager.

cli[command.surface.cache.clean]
The `cache clean` command must remove the contents of the resolved cache directory.

cli[command.surface.home]
The `home` command group must expose the `show` and `open` subcommands.

cli[command.surface.home.show]
The `home show` command must print the resolved application home directory.

cli[command.surface.home.open]
The `home open` command must open the resolved application home directory in the platform file manager.

## Parser Model

cli[parser.args-consistent]
The structured CLI model must serialize to command line arguments consistently for parse-safe values.

cli[parser.roundtrip]
The structured CLI model must roundtrip through argument serialization and parsing for parse-safe values.

## Path Resolution

cli[path.app-home.env-overrides-platform]
If `TEAMY_HYPER_BACKUP_EXPLORER_HOME_DIR` is set to a non-empty value, it must take precedence over the platform-derived application home directory.

cli[path.cache.env-overrides-platform]
If `TEAMY_HYPER_BACKUP_EXPLORER_CACHE_DIR` is set to a non-empty value, it must take precedence over the platform-derived cache directory.
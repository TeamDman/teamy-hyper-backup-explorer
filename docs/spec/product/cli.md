# CLI

This specification covers the current bootstrap command line behavior exposed by `teamy-hyper-backup-explorer`.

## Command Surface

cli[command.surface.core]
The CLI must expose the `cache` and `home` command groups.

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
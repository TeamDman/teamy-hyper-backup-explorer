# UI

This specification covers the planned native Windows UI behavior exposed by the `ui` subcommand in `teamy-hyper-backup-explorer`.

## Command Surface

ui[command.surface.ui]
The CLI must expose a `ui` subcommand.

ui[command.surface.ui.bkpi-path]
The `ui` subcommand must accept a path to a `SynologyHyperBackup.bkpi` file.

## Startup

ui[startup.validates-backup]
The `ui` subcommand must validate the requested backup before opening the UI.

ui[startup.shows-open-backup]
The UI must indicate which backup is currently open.

## Layout

ui[layout.uses-egui-tiles]
The UI must use `egui_tiles` for its workspace layout.

ui[layout.includes-backup-tree-pane]
The UI must include a pane that shows the backup file tree.

ui[layout.includes-preview-workspace-pane]
The UI must include a preview workspace pane.

ui[layout.includes-output-destinations-pane]
The UI must include a pane that shows output destinations.

ui[layout.includes-queue-pane]
The UI must include a pane that shows extraction queue state.

## Backup Tree

ui[tree.rooted-at-virtual-root]
The backup tree must be rooted at the virtual root `/`.

ui[tree.lazy-expansion]
The backup tree must load child directories lazily when expanded.

ui[tree.supports-selection]
The backup tree must support selecting a virtual path.

ui[tree.supports-discontinuous-multi-selection]
The backup tree must support discontinuous multi-selection.

ui[tree.supports-range-selection]
The backup tree must support range selection.

ui[tree.supports-file-drag]
The backup tree must support dragging files toward an output destination.

## Output Destinations

ui[output.supports-multiple-destinations]
The UI must allow managing one or more output destinations.

ui[output.accepts-drops]
Output destinations must act as drop targets for queued extraction work.

ui[output.rejects-backup-root-destinations]
The UI must reject output destinations that point inside the backup root.

## Queue

ui[queue.records-source-and-destination]
Queue items must record both the source virtual path and the destination filesystem path.

ui[queue.shows-job-lifecycle]
The queue must show pending, active, completed, and failed work.

ui[queue.preserves-failure-details]
Failed queue items must preserve an error message for inspection.

## Progress

ui[progress.shows-byte-throughput]
The UI must show bytes-per-second progress information for extraction work.

ui[progress.shows-item-throughput-when-meaningful]
The UI must show items-per-second progress information when that metric is meaningful.

ui[progress.shows-eta]
The UI must show an ETA derived from available progress signals.

## Preview

ui[preview.shows-most-recent-selection]
The preview workspace must show the most recently added selected item.

ui[preview.supports-image-files]
The initial preview implementation must support image files.

ui[preview.supports-multiple-preview-slots]
The preview workspace must provide multiple preview slots in addition to the most-recent-selection preview.

ui[preview.slots.accept-drops]
The preview workspace must allow dragging files onto preview slots.

ui[preview.cache.bounds-memory-use]
The preview system must keep extracted preview bytes in a bounded in-memory cache and avoid loading overly large files for preview.

ui[preview.cache.reuses-loaded-file-bytes]
The preview system must cache file bytes in a reusable form so later UI actions can reuse in-memory file contents instead of rereading the backup when possible.

## Interaction Fallbacks

ui[interaction.supports-non-drag-enqueue]
The UI must provide a non-drag fallback for enqueueing extraction work.
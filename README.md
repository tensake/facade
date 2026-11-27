# Facade

All-in-one app for sorting, backing up or setting up workflows for folders or files.

Facade watches folders, reacts to files that appear or change, and runs tasks. You describe what should happen in a single config file, and Facade does it in the background so you don't have to.

## Features

- Listen to file events (new, edit, delete) or run on a schedule.
- Define rules in order that run tasks like transcoding, syncing, executing scripts and a lot more.

## Structure

```
src/
├── main.rs
├── lib.rs
├── types.rs
├── cli.rs
│
├── config/
│   └── mod.rs
│
├── db/
│   └── mod.rs
│
├── pipeline/
│   └── mod.rs
│
├── tasks/
│   ├── mod.rs
│   ├── transcoder.rs
│   ├── rclone.rs
│   ├── copy.rs
│   ├── move.rs
│   ├── webhook.rs
│   └── exec.rs
│
├── helper/
│   ├── mod.rs
│   ├── watcher.rs
│   ├── cron.rs
│   ├── web.rs
│   └── filter.rs
```

### Module descriptions
- **main.rs**: manages the CLI, creates the app or runs the pipeline directly via `run` argument.
- **cli.rs**: logic for handling CLI commands, mappings for the web API.
- **lib.rs**: main daemon state. Spawns the watcher, runs the pipeline for each file, spawns the web API and responds to requests on the specified port (default `41014`).
- **Config**: parses the config, validates it and provides methods to get it.
- **Db**: keeps track of rules, tasks and files (see [Database](#database)).
- **Pipeline**: `PipelineCtx`, runs the task chain, handles errors and retries.
- **Tasks**: Task trait, logic for each task and the registry.
- **Helper**: helpers for the web API, the `notify` watcher loop with settle/reschedule handling, cron, `.facade-ignore` file and exclusion filtering.

## Defaults

Defaults are hardcoded and not configurable. They apply when a rule doesn't set the field:

- `watch = false`
- `recursive = true`
- `on = ["new"]`
- `exclude`: hidden files and common temp/lock files (see [Ignored files](#ignored-files))
- A rule with neither `cron` nor `watch` only runs when triggered manually (`facade trigger`).

## Rule Pipeline

The pipeline receives a rule config and a file path, then runs the rule's tasks in the order they are written in the config.

### Current file

The pipeline keeps a "current file". Each task receives the previous task's output as its input and may replace it. For example, `transcode` produces a new file and the following `rclone` task uploads that output.

### Task results

Every task returns one of:

- **pass**: continue to the next task.
- **fail**: stop processing this file. A failure is either *retryable* (network down, file changed while processing) or *final* (corrupt file, bad config). Only retryable failures are retried.
- **terminate**: stop the pipeline for this file without an error (used by the `remove` task).

### Retrying a file

After each successful task, Facade saves the task position, the rule revision, and the current file's path, size, and modification time. For example, if `transcode` and `rclone` succeed but `exec` fails with a retryable error, Facade retries `exec` with the transcoded file. `remove` runs only after `exec` succeeds.

A retry can resume when the rule revision and saved file still match. If the file changed, disappeared, or the rule was edited, the previous run remains visible in `status` with the reason it cannot resume. Processing a newer file version starts a new run.

Facade records a task as in progress before running it. If it crashes before recording the result, the task is marked interrupted on startup. A script, webhook, or upload may already have taken effect, so interrupted tasks with uncertain outcomes require an explicit retry.

### `match`

A task with `match` only runs if the file matches. If it doesn't match, the task is skipped and the pipeline continues with the next one.

### Groups

Tasks that share a `group` are a pick-one:

- The group's tasks are evaluated in order and the **first** task whose `match` passes runs. The rest of the group is skipped and the pipeline continues with the task after the group.
- A task without `match` is the group's default: it runs when nothing before it matched. There can be only one default per group and it must be the last one.
- Group members must be next to each other in the config.
- `match` is tested against the file as it was when the group was entered.
- `remove` terminates the whole pipeline, so tasks after the group (a webhook, for example) don't run for removed files.

Tasks without a group run in order as usual.

### Validation on load

Safety comes from validating the config when it is loaded, not from reordering tasks. Facade warns or errors on mistakes such as:

- a task placed after a `remove` that can never run
- an `exec` task with an empty `path`
- a missing `dest` on tasks that need one
- a rule without any path
- `delete` in `on` combined with tasks that need the file
- a group with more than one default, a default that isn't last, or members that aren't adjacent

### Transcoding

`transcode` works on a temporary file and replaces the original only after the transcode succeeds. The temp file is created next to the original file (same filesystem, so the swap is an atomic rename) and its name starts with `.facade-tmp-`.

## File Detection

The watcher (`notify`) only reports that *something happened* at a path. It never decides whether a file is ready. That is done by the same stat-based logic on every OS, even if it is a bit slower than platform-specific signals.

### Events

`on` selects which events trigger a watch rule:

- **new**: a file was created, or renamed/moved into the folder (browsers write `file.crdownload` and rename it when done).
- **edit**: a file was modified.
- **delete**: a file was removed, or renamed/moved out of the folder. Only valid with tasks that don't need the file (`exec`, `webhook`).

Cron rules have no events: each scan treats files that are unknown to the database, or changed since their recorded size/mtime, as new or edited.

### First run

A rule's first scan processes all existing files that pass its filters, including files already present when a root is added. For watch rules this happens on startup or when the root is added on reload. Scheduled and manual rules do it on their first run.

When checking a new rule or root, Facade reports how many existing files match and flags tasks that can overwrite or remove them. Use `facade trigger <rule> --dry-run` to see the selected files and planned actions before starting the daemon. The preview reads the local config and leaves the files and processing history unchanged.

### Waiting for files that are still being written

Files must be settled before a pipeline starts.

**Watch rules** use a settle tracker in the watcher stage (async timers, never the queue worker):

1. Each event for a path starts or restarts a short quiet timer (about 2 seconds). Events for the same path are coalesced.
2. When the timer fires, the file is checked: size and mtime must be unchanged since the last look, and on Windows an exclusive open must succeed (it fails while another process has the file open for writing).
3. If the file is ready, the trigger is pushed to the queue together with its size/mtime snapshot.
4. If it is not ready (or it lives on a network share where signals are unreliable), it is rescheduled to run later in the queue, for example after a minute. When the item comes due, the file is compared against the stored snapshot. If it changed, it is rescheduled again, up to a capped number of attempts. After that Facade logs it and gives up until the next event or cron scan.
5. On startup, watch rules run one database-checked scan so files that arrived while Facade was off, or that were waiting in an in-memory reschedule, are not missed.

**Cron rules** do no waiting: a file that isn't ready is skipped and picked up by the next scan.

Files waiting to settle are kept outside the run history. Facade starts recording task progress once the pipeline begins.

### Changes during a pipeline

The pipeline snapshots the current file's size and mtime when it starts and checks them again right before each destructive step (the transcode swap, `move`, `remove`). If they differ, the pipeline aborts with a retryable "file changed" result, and the next event or scan triggers it again. No file locking is needed.

### Ignored files

Hardcoded excludes (overridable with `exclude`, see the config below):

- hidden files (names starting with `.`, and the hidden attribute on Windows)
- temp and lock files: `*.tmp`, `*.part`, `*.crdownload`, `~$*`, `.~lock.*`, `*.swp`

Facade's own temp files (`.facade-tmp-*`) are always ignored, even with `exclude = false`.

### Avoiding loops and reprocessing

- A file's identity is `(rule, path, size, mtime)`. Restarts and cron scans skip versions with a final result. Unfinished runs follow the retry rules above. There is no hashing on the normal path.
- After Facade writes a file into a watched folder (transcode swap, `move`, `copy`), it stats the final file and records its `(path, size, mtime)` as produced by Facade. The resulting watcher event matches that record and is ignored. Events for paths owned by a running pipeline are also ignored while it runs.

### Renames

- **Renamed or moved into the folder:** treated as `new`.
- **Renamed or moved out of the folder:** treated as `delete`.
- **Renamed inside the folder:** the new path is a new file and is processed as such. `rclone copy` only adds files, so the old name stays in the cloud. Mirroring renames is a job for a future `rclone-sync` task.
- **Facade's own renames:** handled automatically (see above).
- **Watched root folder renamed, deleted or unmounted:** logged as a warning and shown as unhealthy in `status`. Facade re-attaches when the path comes back.
- **Renamed subfolder:** there are no per-file events for it, so its files appear as new on the next cron scan or restart. This is a known limitation.

## Database

- **Rule logs**: when each rule was triggered and how it ended. `@daily` catch-up relies on the persisted last-run time here.
- **File logs**: processing runs keyed by `(rule, path, size, mtime)`, with task progress, retry or interruption state, and final result. Facade also records which files it produced for watcher loop prevention.

## Web API and security

The server exposes a web API on port `41014` (default) used by the CLI.

- All requests require a secret. It is read from the `FACADE_SECRET` environment variable or a `.env` file, never from the config, so config backups don't leak it.
- The server binds to localhost. With `noauth = true` any local user can trigger your rules, so only use it on machines you trust.
- The API never accepts task definitions. It can only trigger rules that already exist in the config, so `run` (anonymous tasks) executes locally in the CLI and needs no server.

## Config file style

```toml
# --------------------------------------------------
#      FACADE CONFIG
# --------------------------------------------------
checkupdate = true

# The secret for web API requests is read from the FACADE_SECRET environment
# variable or a .env file. The API can be used without authentication only
# with noauth = true.
noauth = false

# --------------------------------------------------
#      RULES
# --------------------------------------------------
# Tasks run top to bottom, in the order they are written.
# Each task receives the output file of the previous task.

# Back up documents to the cloud every day at 03:30.
[rule.documents]
# NOTE: only cron or watch can exist, watch is in priority if both are specified
cron = "30 3 * * *"
# Listen to changes in the directory and respond right away?
watch = false
# Events that trigger tasks (watch rules only): new, edit, delete. Default is ["new"].
# "delete" can only be used with tasks that don't need the file (exec, webhook).
on = ["new", "edit"]

# If false, only files in the root of the directory are processed,
# files in nested directories are ignored. Default: true.
recursive = true

# rclone style filter for excluding objects.
#
# The priority is like this (from smallest to biggest priority):
# - defaults (hidden files, temp and lock files)
# - .facade-ignore file in the directory
# - anything set on the rule manually (like [".git/**", "node_modules/**", "*.tmp"])
#
# If exclude is set to false nothing will be excluded
# (Facade's own temp files are always ignored).
exclude = []
path = ["/home/user/Documents", "/home/user/Work"]  # several folders can be specified

[[rule.documents.task]]
type = "rclone"
# Destination. The name of the drive is specified in dest.
dest = "drivename:backup/docs"
# Path to rclone config
rcloneconfig = "" # default at .config/rclone will be used, or specify path
# Settings that start with 'rclone' are added to the rclone command
# arguments and override arguments set by the app.
# rclonetransfers = 4
# rclonebwlimit = "10M"
# rclonecheckers = 8
# rcloneimmutable = true # Do not overwrite the file in remote once it is there.

# Second remote: multiple tasks of the same type are allowed.
[[rule.documents.task]]
type = "rclone"
dest = "otherdrive:backup/docs"

[[rule.documents.task]]
type = "webhook"
method = "POST"
url = "https://example.com/"

# Gameplay clips: transcode, upload, then delete locally.
[rule.videos]
path = "/home/user/Videos"
watch = true

[[rule.videos.task]]
type = "transcode"
videocodec = "av1"
videoframerate = 30
videobitrate = 3000 # Kbps
videoresolution = "1920:1080"
videoscale = "down"
videopreset = "fast"
videocrf = 24

audiocodec = "opus"
audiobitrate = 128

imagecodec = "avif"

[[rule.videos.task]]
type = "rclone"
dest = "drivename:backup/videos"

# Script run after upload. Skipped with a warning if path is empty.
# Scripts are supplied the following env variables:
# - FACADE_TRIGGER
# - FACADE_PATH
# - FACADE_RULE
[[rule.videos.task]]
type = "exec"
path = "/home/user/scripts/notify.sh"

# Deletes the local (transcoded) file. It is only reached when every
# task above passed.
[[rule.videos.task]]
type = "remove"

[rule.archive]
path = "/home/user/Archive"
cron = "@daily" # guaranteed to run at least once a day (even if the server was offline at 00:00)

[[rule.archive.task]]
type = "copy"
dest = "/home/user/archive/%d-%m-%Y" # replaced with the date

# Delete exe files, transcode media, move everything else, then notify.
[rule.downloads]
path = "/home/user/Downloads"
cron = "@daily"

# Tasks with the same group are a pick-one: the first task whose match passes
# runs, the rest of the group is skipped. A task without match is the default
# and must be last in its group.
#
# If the file matches, it is deleted and the pipeline terminates.
[[rule.downloads.task]]
type = "remove"
group = "sort"
match = ".*\\.exe$"
trash = false # default is true

# Transcode audio/image/video files (uses defaults).
[[rule.downloads.task]]
type = "transcode"
group = "sort"
match = "(?i).*\\.(mp4|mkv|mov|mp3|flac|wav|png|jpg|jpeg)$"

# Default for the group: everything that matched nothing above.
[[rule.downloads.task]]
type = "move"
group = "sort"
dest = "~/Documents/"

[[rule.downloads.task]]
type = "webhook"
# no group, runs for everything that reaches it
url = "https://example.com/"
```

## CLI commands

```
usage: facade [commands] [args]

commands:
	start            # Start facade.
	status           # Show daemon and rule status, including failures and pending retries.
	config           # Show which config file is used right now.
	check            # Validate config and tool dependencies and report first-run scope.
	reload           # Reload configuration.
	trigger <rule>   # Queue a configured rule on the daemon.
	trigger <rule> --dry-run  # Preview selected files and actions without queueing work.
	run              # Run anonymous task for specified file/folder once.
	                 # This does not require a running server.

options:
	-d               # Start facade as daemon.
	-v               # Use verbose logging.
	-h               # Show this message.
```

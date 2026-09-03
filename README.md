# Facade

All-in-one app for sorting, backing up or setting up workflows for folders or files.

## Features
- listen to new files, file changes and other events
- define rules that run tasks like transcoding/copying/syncing/execute script etc.
- send webhook on completion or run script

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
- **main.rs**: manages cli, creates app or calls pipeline if run argument.
- **cli.rs**: has logic for handling cli commands, mappings for web api.
- **lib.rs**: main daemon state, spawns watcher and runs pipeline for each file, spawns web api and responds to requests for specified port (default port is 41014).
- **Config**: Logic for parsing the config and providing methods to get it, Config order for merging: Defaults -> Used Profile Defaults -> Task Config.
- **Db**: Db struct, keeps track of rules, tasks and files.
- **Pipeline**: PipelineCtx, runs action chain, handles errors.
- **Tasks**: Task trait, logic for tasks and registry.
- **Helper**: helper functions and methods for App and other things such as web api, notify watcher loop and .facade-ignore and exclusion filtering.

## Rule Pipeline
- event handling
- filter
- execonstart
- transcode
- move
- rclone/copy
- webhook
- execonfinish
- remove
- mark as completed and register in db

## Config file style
```toml
# --------------------------------------------------
#      FACADE CONFIG
# --------------------------------------------------
checkupdate = true

# --------------------------------------------------
#      PROFILES
# --------------------------------------------------
# Set custom profiles presets and use them in rules.
# Profiles can be specified with global settings like cron, watch or trash etc.
# Also tasks can be specified in profile, and all fields that start have *.task will be executed.

# Profile that will be used by default if no profile is specified.
# Overrides hardcoded defaults.
[profile.default]
# NOTE: only cron or watch can exist, watch is in priority if both are specified
cron = "0 3 * * *"
# Listen to changes to the directory and respond right away?
watch = false
# Move the file to the bin if tasks completed successfully?
trash = false
# Should nested directories be transferred to and files in them?
recursive = false

# rclone style filter for excluding objects.
#
# The priority is like this (from smallest to biggest priority):
# - defaults
# - profile defaults
# - .facade-ignore file in the directory
# - anything set here manually (like [".git/**", "node_modules/**", "*.tmp"])
#
# if exclude set to false nothing will be excluded.
exclude = []

# Custom another videos profile
[profile.videos]
trash = true
watch = true
recursive = true

# Defaults for transcoding files.
# NOTE: only applies to rules that use videos profile.
[[profile.videos.task]]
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

# Defaults for executing scripts.
[[profile.videos.task]]
type = "exec"
when = "end" # or start
# Script that will be executed when new file is detected, 
# it will wait for the script to finish before processing the file.
# Scripts will be suplied following env variables:
# - FACADE_TRIGGER
# - FACADE_PATH
# - FACADE_RULE
path = "" # Path to script

# --------------------------------------------------
#      RULES
# --------------------------------------------------
# Set rules that will be executed.

# Inherits from default profile as no profile is set
[rule.documents]
cron = "0 30 * * *"  # overrides profile.default for cron
path = "/home/user/Documents"
recursive = true

# Defaults for webhook requests.
# NOTE: only applies to documents rule
[[rule.documents.task]]
type = "webhook"
method = "POST"
url = "https://example.com/"

[[rule.documents.task]]
type = "rclone"
# Destination
dest = "drivename:backup/docs"
# Path to rclone config
# Name of the drive should be specified in dest.
rcloneconfig = "" # default at .config/rclone will be used, or specify path
# Settings that start with 'rclone' will be automatically
# added to rclone command arguments, overrides arguments set by app.
# rclonetransfers = 4 
# rclonebwlimit = "10M" 
# rclonecheckers = 8
# rcloneimmutable = true # Do not overwrite the file in remote once it is there.

[rule.videos]
profile = "videos"
path = "/home/user/Videos"

[[rule.videos.task]]
type = "rclone"
dest = "drivename:backup/videos"

[rule.archive]
path = "/home/user/Archive"
cron = "@daily" # will be guaranteed to run at least once a day (even if server was offline at 00:00)
recursive = false

[[rule.archive.task]]
type = "copy"
dest = "/home/user/archive/%d-%m-%Y" # will replace with date

[rule.downloads]
path = "/home/user/Downloads"
cron = "@daily"
recursive = true

# Runs on all files matching regex, highest priority.
[[rule.downloads.task]]
type = "remove"
priority = 100 # highest priority
match = ".*\\.exe$"
trash = false

# Transcode all audio/image/video files (uses defaults).
# Default priority is 10, and this will run normally.
[[rule.downloads.task]]
type = "transcode"

# priority = 0 means running as fallback, after all tasks have finished.
[[rule.downloads.task]]
type = "move"
dest = "~/Documents/"
priority = 0
```

## CLI commands
```
usage: facade [commands] [args]

commands:
	start            # Start facade.
	status           # Show if facade instance is running and number of rules.
	config           # Show which config file is used right now.
	reload           # Reload configuration.
	trigger          # Trigger specified rule from config (adds to queue).
	run              # Run anonymous task for specified file/folder once.

options:
	-d               # Start facade as daemon.
	-v               # Use verbose logging.
	-h               # Show this message.
```

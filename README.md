All-in-one app for sorting, backing up or setting up workflows for folders or files.

## Features
- listen to new files, file changes and other events
- define rules that run tasks like transcoding/copying/syncing/execute script etc.
- send webhook on completion or run script

## Structure
```
src/
├── main.rs
├── lib.rs                  # App struct and state, spawns watcher and runs tasks
├── types.rs
│
├── config/
│   │                       # Defaults -> Used Profile Defaults -> Task Config
│   └── mod.rs              # All logic for parsing the config and etc.
│
├── db/ 
│   └── mod.rs              # Db struct, keeps track of rules, tasks and files
│
├── pipeline/ 
│   └── mod.rs              # PipelineCtx, runs action chain, handles errors
│
├── tasks/ 
│   ├── mod.rs              # Task trait + registry 
│   ├── transcoder.rs 
│   ├── rclone.rs
│   ├── copy.rs
│   ├── move.rs
│   ├── webhook.rs 
│   └── exec.rs
│
├── helper/
│   ├── mod.rs
│   ├── watcher.rs          # notify watcher thread
│   ├── cron.rs
│   └── filter.rs           # .facade-ignore and exclusion filtering
```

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
cron = "0 3 * * *"
# Move the file to the bin if transferred successfully?
trash = false
# Listen to changes to the directory and respond right away?
watch = false
# Should nested directories be transferred to and files in them?
recursive = false

# rclone style filter for excluding objects.
#
# The priority is like this (from smallest to biggest priority):
# - defaults
# - profile defaults
# - .backup-ignore file in the directory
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
audiocodec = "opus"
imagecodec = "jpeg"
crf = 28 
preset = "fast"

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
recursive = true

# Defaults for webhook requests.
# NOTE: only applies to documents rule
[[rule.documents.task]]
type = "webhook"
method = "POST"
url = "https://example.com/"

[[rule.documents.task]]
type = "rclone"
# Destination and from
from = "/home/user/Documents"
to = "drivename:backup/docs"
# Name of the drive to use
remote = "drivename"
# Path to rclone config
rcloneconfig = "" # default at .config/rclone will be used, or specify path
# Settings that start with 'rclone' will be automatically
# added to rclone command arguments, overrides arguments set by app.
# rclonetransfers = 4 
# rclonebwlimit = "10M" 
# rclonecheckers = 8
# rcloneimmutable = true # Do not overwrite the file in remote once it is there.

[rule.videos]
profile = "videos"

[[rule.videos.task]]
type = "rclone"
from = "/home/user/Videos"
to = "drivename:backup/videos"
remote = "drivename"

[rule.downloads]
profile = "downloads" # no profile defined = no config, even default profile
cron = "@daily" # will be guaranteed to run at least once a day (even if server was offline at 00:00)
recursive = true

[[rule.downloads.task]]
type = "copy"
from = "/home/user/Downloads"
to = "/home/user/archive/Downloads/%d-%m-%Y" # will replace with date
```

## CLI commands
```
usage: facade [commands] [args]

commands:
	start            # Start facade.
	config           # Show which config file is used right now.
	sync             # Copy entire cloud storage to another drive like USB.
	                 # Useful for backing up cloud to another drive. 
	                 # Can specify only a specific folder like "/backup/docs"
	reload           # Reload configuration.
	trigger          # Trigger specified task immediately.
	task             # Run anonymous task for specified file/folder once.

options:
	-d               # Start facade as daemon.
	-v               # Use verbose logging.
	-h               # Show this message.
```

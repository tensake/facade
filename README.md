<p align="center">
  <img src="assets/facade.png" alt="Facade logo" width="160">
</p>

<h1 align="center">Facade</h1>

<p align="center">An all-in-one app for setting up workflows for your files.</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-%23000000.svg?e&amp;logo=rust&amp;logoColor=orange" alt="Rust"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-green" alt="GPL 3.0"></a>
  <a href="https://github.com/tensake/facade/releases"><img src="https://img.shields.io/github/v/release/tensake/facade" alt="Release"></a>
  <a href="https://deepwiki.com/tensake/facade"><img src="https://deepwiki.com/badge.svg" alt="Ask DeepWiki"></a>
</p>

## Quick start

### Installation

Pick a method to install facade for your OS. You may also need ffmpeg and rclone.

#### Arch Linux (x86-64)

With `base-devel` installed, run `makepkg -si` from [`packaging/arch`](packaging/arch).

```sh
git clone https://github.com/tensake/facade
cd facade/packaging/arch
makepkg -si
```

#### Other Linux distros

Download the Linux ZIP for your architecture from [GitHub Releases](https://github.com/tensake/facade/releases). Extract it and run the installer from the extracted directory.

```sh
sh install.sh
```

The installer puts `facade` in `~/.local/bin` by default. Add that directory to your `PATH` if needed.

#### Windows

Download the Windows ZIP for your architecture from [GitHub Releases](https://github.com/tensake/facade/releases). Extract it and run the installer from the extracted directory.

```ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1
```

Open a new terminal to pick up the updated `PATH`.

#### From source

Clone the repo and then run `cargo install --locked --path .`.

### Configuration

Copy [`config.example.toml`](config.example.toml) to `~/.config/facade/config.toml`, uncomment a rule, and set its paths. You can also use `--config FILE` to load a different file. For daemon commands such as `facade trigger`, set `FACADE_SECRET` or use `noauth = true` on a trusted machine.

```sh
facade check # Validate configuration
facade start
```

To start Facade automatically, configure your system to run `facade start` when you log in.

### Stay up-to-date

`facade update` updates release archive installations automatically. For Arch packages and Cargo installs, it tells you how to update.

```sh
facade update
```

## Features

- Watch folders, run on a cron schedule, or trigger a rule from the CLI.
- Copy, move, trash, and transcode files. Upload with rclone, run scripts, or send webhooks.
- Match files with regular expressions and route outputs with scripts.

## Building

To build facade from source, clone the repository and then run:

```sh
cargo build
```

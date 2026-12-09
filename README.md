## Vortex Minecraft Launcher NG

Fast, lightweight and easy to use Minecraft launcher. Currently only available for Linux.

NG version is a Rust rewrite of the original version (https://github.com/Kron4ek/minecraft-vortex-launcher) written in PureBasic, with bug fixes, improvements and new features.

## New features

- **Microsoft account login** — you can now sign in to your Microsoft account to play on servers that require authentication. The game must be purchased, of course.
- **Command line interface** — it is now possible use the launcher without graphical interface, you can run the game and download game files from the CLI.

## Features

* Lightweight and fast
* Open-Source
* Supports all Minecraft versions
* Supports Forge and other APIs
* Downloads all Minecraft versions
* Downloads missing libraries
* Supports signing in with a Microsoft account
* Can be used without graphical interface
* Doesn't require Java to work (the launcher itself, not the game)
* Can work fully offline

## AI

The code was generated entirely locally using Pi and Qwen4-35B-A3B, in an environment with no internet connection. Manually tested by me.

There may be still be bugs. And the code may contain oddities, since it's AI-generated.

## Download

Check the [**Releases**] page to download the latest launcher version.

## Building

### Prerequisites

- [Rust](https://rustup.rs/) (edition 2021 toolchain)

### Build

```sh
cargo build --release
```

The resulting binary is at `target/release/vlauncher`.

### Run

```sh
./target/release/vlauncher
```

The launcher resolves all relative paths (game directory, config, etc.)
against the directory containing the executable. Place it in the directory you want to use as the game directory.

### Third-party projects

Thanks to the https://github.com/PrismarineJS/prismarine-auth project for creating a detailed example of how to sign in to a Microsoft account.
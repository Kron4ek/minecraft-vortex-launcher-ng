## Vortex Minecraft Launcher NG

Fast, lightweight and easy to use Minecraft launcher. Available for Linux and Windows.

This is a rewrite in Rust of [the original launcher](https://github.com/Kron4ek/minecraft-vortex-launcher) (that was written in PureBasic), with bug fixes, improvements and new features.

## Download

Check the [**Releases**](https://github.com/Kron4ek/minecraft-vortex-launcher-ng/releases) page to download the latest launcher version.

## New features

- **Microsoft account login** — you can now sign in to your Microsoft account to play on servers that require authentication. The game must be purchased, of course.
- **Command line interface** — it is now possible use the launcher without graphical interface, you can run the game and download game files from the CLI.
- **Profile manager** - it is now possible to use different game directories within a single instance of the launcher. Each with its own settings, versions, mods, etc.
- **Automatic handling of Java runtimes** - the launcher automatically downloads the appropriate Java runtime when you download the game files and uses it to launch the game. If you want, you can still use custom Java runtimes by enabling the "Use custom Java" option in the launcher settings.

## Features

* Lightweight and fast
* Open-Source
* Cross-platform
* Supports all Minecraft versions
* Supports Forge and other APIs
* Downloads all Minecraft versions
* Downloads missing libraries
* Supports signing in with a Microsoft account
* Can be used without graphical interface
* Doesn't require Java to work (the launcher itself, not the game)
* Can work fully offline

## CLI

```
$ ./vlauncher --help
Vortex Minecraft Launcher NG v1.0
Usage: vlauncher [OPTIONS]
Options:
--version <id>       Run the specified installed version (launches the game)
--versions           Show all downloaded versions
--username <name>    Set the player name (overwritten by the Microsoft account
name when logged in)
--ram <MB>           Set the amount of RAM in megabytes
--download-list      Show versions available for download (releases only)
--download-list-all  Show all versions available for download
--download <id>      Download the specified version, printing progress
--redownload         With --download: force re-downloading all files
--help, -h           Show this help and exit
With no options the launcher opens its graphical window.
```


## Java requirements for the game

Note that different Minecraft versions require different minimum Java versions. Use can use:

* Java 8 for Minecraft 1.16.5 or older
* Java 17 for Minecraft 1.17 - 1.20.4
* Java 21 for Minecraft 1.20.5 - 1.21.11
* Java 25 for Minecraft 26.1 or newer

The launcher handles this automatically, so you only need to keep this in mind if you are going to use a custom Java runtime.

## Screenshots

<img width="382" height="383" alt="screenshot1" src="https://github.com/user-attachments/assets/0f17c978-1b41-4404-8777-cae36f5fb47c" />
<img width="382" height="383" alt="screenshot3" src="https://github.com/user-attachments/assets/ef387894-53ad-49e0-8402-d3bc28973da8" />
<img width="382" height="383" alt="screenshot2" src="https://github.com/user-attachments/assets/1650f326-e1ca-4975-8b4c-aea2a6803398" />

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

## AI

The code was generated entirely locally using Pi and Qwen4-35B-A3B, in an environment with no internet connection. Manually tested by me.

There may still be bugs. And the code may contain oddities, since it's AI-generated.

## Third-party projects

Thanks to the https://github.com/PrismarineJS/prismarine-auth project for creating a detailed example of how to sign in to a Microsoft account.

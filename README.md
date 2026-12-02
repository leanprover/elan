# elan: Lean version manager

*elan* is a small tool for managing your installations of the [Lean theorem prover](https://leanprover.github.io). It places `lean` and `lake` binaries in your `PATH` that automatically select and, if necessary, download the Lean version described in your project's `lean-toolchain` file.
You can also install, select, run, and uninstall Lean versions manually using the commands of the `elan` executable.

```shell
~/my/package $ cat lean-toolchain
nightly-2023-06-27

~/my/package $ lake --version
info: downloading component 'lean'
Total: 181.0 MiB Speed:  17.7 MiB/s
info: installing component 'lean'
Lake version 4.1.0-pre (Lean version 4.0.0-nightly-2023-06-27)

~/my/package $ elan show
installed toolchains
--------------------

nightly (default)
nightly-2022-06-27

active toolchain
----------------

nightly-2023-06-27 (overridden by '/home/me/my/package/lean-toolchain')
Lean (version 4.0.0-nightly-2023-06-27, commit bb8cc08de85f, Release)
```

# Installation

## Manual Installation

**Linux/macOS/Cygwin/MSYS2/git bash/...**: run the following command in a terminal:

```bash
curl https://elan.lean-lang.org/elan-init.sh -sSf | sh
```

**Windows**: run the following commands in a terminal (Command Prompt or PowerShell ≥ version 7.4.1):
```bash
curl -O --location https://elan.lean-lang.org/elan-init.ps1
powershell -ExecutionPolicy Bypass -f elan-init.ps1
del elan-init.ps1
```

Alternatively, on **any supported platform**: Grab the [latest release](https://github.com/leanprover/elan/releases/latest) for your platform, unpack it, and run the contained installation program.

The installation will tell you where it will install elan to (`~/.elan` by default), and also ask you about editing your shell config to extend `PATH`. elan can be uninstalled via `elan self uninstall`, which should revert these changes.

## Network mirrors

Set `ELAN_DOWNLOADER_CONFIG` to a file using Bazel's downloader config format:

```text
rewrite (release\.lean-lang\.org)(.*) https://mirror.example/lean$2
rewrite (github\.com)(.*) https://mirror.example/github$2
rewrite (api\.github\.com)(.*) https://mirror.example/github-api$2
rewrite (raw\.githubusercontent\.com)(.*) https://mirror.example/github-raw$2
block *
allow mirror.example
all_blocked_message Configure access to the company mirror.
```

Rules use `rewrite PATTERN REPLACEMENT`, `allow HOST`, `block HOST`, and the optional
`all_blocked_message MESSAGE`. Rewrites match the complete URL after its scheme, and `$1`,
`$2`, ... in the replacement refer to capture groups. Bazel's `${N}`,
`urlencode($N)`, `${urlencode($N)}`, and backslash escape forms are supported. Every matching
rewrite produces a candidate, and Elan tries them in config order. `allow` takes precedence over
`block`. A host match includes its subdomains; `block *` blocks every host not explicitly allowed.
Rewrites are applied before host checks and also cover URLs supplied by release metadata.

## NixOS

The toolchains downloaded by elan require some patching on NixOS, which is done automatically by the version available in Nixpkgs.
```bash
$ nix-env -iA nixpkgs.elan
```

# Prerequisites

On some systems, `lake` will not work out of the box even if installed through elan:

* You'll need [git](https://git-scm.com/download) to download dependencies through `lake`.

# Beam commands

Elan also installs `lean-beam` and `lean-beam-mcp` proxies. They use the same toolchain selection as `lake`, including project `lean-toolchain` files, directory overrides, `ELAN_TOOLCHAIN`, explicit `+toolchain` arguments, and locally linked toolchains. The selected toolchain must include the requested Beam executable; Elan does not build or install Beam separately for it.

An MCP client can register the absolute proxy path, `$ELAN_HOME/bin/lean-beam-mcp` (`%ELAN_HOME%\bin\lean-beam-mcp.exe` on Windows), once rather than naming a particular toolchain's binary. If `ELAN_HOME` is unset, its default is `~/.elan` (`%USERPROFILE%\.elan` on Windows). Write the expanded absolute path in the client configuration. The client's launch directory and environment select the toolchain when the server starts. A running server remains on that toolchain; changing the project selector takes effect on its next launch. Elan does not edit MCP client configuration.

Normal `PATH` precedence still applies to bare command names: a standalone Beam command earlier on `PATH` takes precedence over the Elan proxy. An absolute standalone or SDK command path stays pinned to that installation, regardless of `PATH`. In particular, an existing MCP registration naming a standalone command by absolute path must be changed explicitly to use the Elan proxy. When the selected toolchain lacks Beam, the proxy reports the missing binary; an existing standalone installation can still be invoked by its own path.

# Implementation

*elan* is basically a fork of [rustup](https://github.com/rust-lang-nursery/rustup.rs). Apart from new features and adaptions to the Lean infrastructure, these are the basic changes to the original code:

* Replaced every mention of `rustup` with `elan`, `cargo` with `lake`, and `rust(c)` with `lean`
* Merged `CARGO_HOME` and `RUSTUP_HOME`
* Removed options to configure host triple

# Build

If you want to build elan from source, you will need to install [Rust](https://www.rust-lang.org/tools/install) and
Cargo and run the following:

```
cargo build
```

The `elan-init` installer will show up in `target/debug`. This is also the main `elan` executable, so can test that it works by running the following:

```
ln -s ./target/debug/elan-init ./elan
./elan --help
```

On Windows it's
```
mklink elan.exe target\debug\elan-init.exe
elan --help
```

## Build on Windows

The windows build requires a 64-bit developer command prompt and a Windows version of `perl.exe` which you can download
from [https://strawberryperl.com/](https://strawberryperl.com/). Make sure this downloaded perl.exe is the first thing
in your PATH so that the build does not try and use `C:\Program Files\Git\usr\bin\perl.exe`. The git provided version of
perl doesn't work for some reason.

Then you can run `cargo build` as shown above.

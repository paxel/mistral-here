# mistral_here

[![CI](https://github.com/paxel/mistral-here/actions/workflows/ci.yml/badge.svg?branch=summer)](https://github.com/paxel/mistral-here/actions/workflows/ci.yml)
[![Security](https://github.com/paxel/mistral-here/actions/workflows/security.yml/badge.svg?branch=summer)](https://github.com/paxel/mistral-here/actions/workflows/security.yml)
[![CodeQL](https://github.com/paxel/mistral-here/actions/workflows/codeql.yml/badge.svg?branch=summer)](https://github.com/paxel/mistral-here/actions/workflows/codeql.yml)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/paxel/mistral-here/badge)](https://scorecard.dev/viewer/?uri=github.com/paxel/mistral-here)
[![Quality Gate Status](https://sonarcloud.io/api/project_badges/measure?project=paxel_mistral-here&metric=alert_status)](https://sonarcloud.io/summary/new_code?id=paxel_mistral-here)
[![Coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fpaxel%2Fmistral-here%2Fsummer%2F.github%2Fbadges%2Fcoverage-rust.json)](coverage-floors.toml)
[![Coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fpaxel%2Fmistral-here%2Fsummer%2F.github%2Fbadges%2Fcoverage-site.json)](coverage-floors.toml)
[![Coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fpaxel%2Fmistral-here%2Fsummer%2F.github%2Fbadges%2Fcoverage-ui.json)](coverage-floors.toml)
[![Coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fpaxel%2Fmistral-here%2Fsummer%2F.github%2Fbadges%2Fcoverage-phone.json)](coverage-floors.toml)
[![Fuzz](https://github.com/paxel/mistral-here/actions/workflows/fuzz.yml/badge.svg?branch=summer)](https://github.com/paxel/mistral-here/actions/workflows/fuzz.yml)
[![Release](https://img.shields.io/github/v/release/paxel/mistral-here)](https://github.com/paxel/mistral-here/releases)
[![License](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![panic-free](https://img.shields.io/badge/panic--free-linted-success)](Cargo.toml)
[![unsafe](https://img.shields.io/badge/unsafe-forbidden-success)](Cargo.toml)
[![Docs](https://img.shields.io/badge/docs-paxel.github.io-blue)](https://paxel.github.io/mistral-here/)

### TL;DR

Run [Mistral Vibe](https://docs.mistral.com/en/docs/vibe-code) inside a Docker container that
sees the current project and nothing else of your machine. What Mistral may do with git, your cloud
accounts, the network and your tokens is decided before the session starts and enforced from
outside the container.

```
cd ~/projects/foo
mistral_here                      # interactive Mistral Vibe, sandboxed
mistral_here -p "explain main.rs" # anything not a mistral_here flag goes to vibe
mistral_yolo                      # --dangerously-skip-permissions, still sandboxed
```

Inspired by Gordon Beeming's [copilot_here](https://github.com/GordonBeeming/copilot_here), which
does the same for GitHub Copilot CLI.

## Core Features

- **Only the project is visible**: the current directory and the enabled toolchains' caches are mounted, nothing else unless you add it. See [Why a sandbox](https://paxel.github.io/mistral-here/start/why.html).
- **Git modes**: `ro` mounts every `.git` read-only through the kernel, `commit` allows local commits only, `full` allows everything. See [Git modes](https://paxel.github.io/mistral-here/guide/git-modes.html).
- **Cloud modes**: no credentials, read verbs only through shims, or full access for kubectl, terraform, the cloud CLIs and twg. See [Cloud modes](https://paxel.github.io/mistral-here/guide/cloud-modes.html).
- **Toolchains**: `--rust`, `--jvm`, `--node`, `--python`, `--dart`, `--k8s` and more, any combination, one image layer each with caches and a language server. See [Toolchains and images](https://paxel.github.io/mistral-here/guide/toolchains.html).
- **Egress allowlist and recording**: restrict the network to the hosts the toolchains need, and see afterwards what a session talked to. See [Network](https://paxel.github.io/mistral-here/guide/network.html).
- **Company networks**: one `[tls] ca` line makes every client and every image build trust a company CA. See [Company CA, proxy, registry](https://paxel.github.io/mistral-here/guide/company-network.html).
- **Containers in the sandbox**: rootless podman for `docker build`, `docker run` and testcontainers, without the host daemon. See [Containers in the sandbox](https://paxel.github.io/mistral-here/guide/containers.html).
- **Secrets sidecar**: Mistral's token, `GH_TOKEN` and `TWG_TOKEN` stay in a sidecar; the session holds placeholders. See [Secrets sidecar](https://paxel.github.io/mistral-here/guide/secrets.html).
- **Kata microVMs**: run the session in a VM with its own kernel. See [Kata microVM runtime](https://paxel.github.io/mistral-here/guide/kata.html).
- **Phone line**: two sessions on the same work call each other by number. See [Phone line](https://paxel.github.io/mistral-here/guide/phone.html).
- **MCP grants**: no MCP server is inherited; each one is granted by name. See [MCP servers](https://paxel.github.io/mistral-here/guide/mcp.html).

## Quick Start

```sh
brew tap paxel/tap && brew install mistral-here     # or install.sh, or cargo install
mistral_here init                                   # token, config, container home
cd ~/src/foo && mistral_here                        # builds the base image once, then starts
```

Docker (or Docker Desktop, Colima, OrbStack) has to be there first; on Windows everything runs
inside WSL2. Detailed instructions: [**Install**](https://paxel.github.io/mistral-here/start/install.html)
and [**Getting started**](https://paxel.github.io/mistral-here/start/getting-started.html).

## Documentation

The documentation is at **[paxel.github.io/mistral-here](https://paxel.github.io/mistral-here/)**,
one version per release:

- [Start](https://paxel.github.io/mistral-here/start/index.html): why, install, getting started, updating, uninstall, what's new, glossary.
- [Guide](https://paxel.github.io/mistral-here/guide/index.html): one page per topic.
- [Reference](https://paxel.github.io/mistral-here/reference/index.html): flags, configuration, paths, what Mistral is told.

The site is built from [`site/`](site/); `npm ci && npm run site -- --serve` previews it locally.
Ready-to-copy configurations are in [`examples/`](examples/), design decisions in
[`docs/adr/`](docs/adr/), and how to work on mistral_here in [`AGENTS.md`](AGENTS.md).

## License

MIT

# Documentation

The user documentation is a site, built from [`site/`](../site/) and published at
[paxel.github.io/mistral-here](https://paxel.github.io/mistral-here/), one version per release;
`npm ci && npm run site -- --serve` previews it locally. It describes every flag, mode and
configuration key.

## Example configurations

Ready-to-copy `config.toml` files in [`examples/`](../examples/): a minimal
project file, a corporate setup and a multi-toolchain project. Each one
documents the keys it uses; `mistral_here config show` prints the merged result.

## Design decisions

The reasoning behind the locked decisions is in [`adr/`](adr/), one record per
decision: why a Rust binary, how git modes are enforced, the network capture,
the image chain, cloud modes, the egress allowlist, MCP grants, bundled skills,
the company CA mechanism and containers inside the sandbox.

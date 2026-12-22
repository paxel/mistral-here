# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.2.0]

### Fixed
- `mistral_here init` no longer asks for an API key "printed above" after `vibe --setup` (the browser sign-in prints none); a `MISTRAL_API_KEY` already in the environment is used directly ([mhere-1009](https://github.com/paxel/mistral-here/issues/10)).

### Changed
- Cargo dependencies bumped (rustls and two others); the deprecated `rustls::crypto::ring::default_provider` call is replaced ([mhere-1010](https://github.com/paxel/mistral-here/issues/11), [mhere-1013](https://github.com/paxel/mistral-here/issues/14)).

---

Historical changes have been moved to [OLDER_CHANGES.md](OLDER_CHANGES.md).

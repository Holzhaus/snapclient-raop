# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.2](https://github.com/Holzhaus/snapclient-raop/compare/v0.1.1...v0.1.2) - 2026-12-30

### Dependencies

- *(deps)* update rust crate tokio to v1.55.1 ([#44](https://github.com/Holzhaus/snapclient-raop/pull/44))
- *(deps)* lock file maintenance ([#40](https://github.com/Holzhaus/snapclient-raop/pull/40))
- *(deps)* update docker.io/library/rust:1.100-slim-trixie docker digest to ad7ede6 ([#33](https://github.com/Holzhaus/snapclient-raop/pull/33))
- *(deps)* update rust crate tokio to v1.55.0

## [0.1.1](https://github.com/Holzhaus/snapclient-raop/compare/v0.1.0...v0.1.1) - 2026-12-22

### Added

- *(snapcast)* Show receiver and bridge as the client software
- *(health)* Add a health endpoint and container health check

### Dependencies

- *(deps)* update docker.io/library/rust:1.100-slim-trixie docker digest to bdf548b ([#27](https://github.com/Holzhaus/snapclient-raop/pull/27))

### Fixed

- *(snapcast)* Empty the client's unused playback queue
- *(timeline)* Free played audio while the stream continues
- *(snapcast)* Give up connecting to the server after 10 s

## [0.1.0](https://github.com/Holzhaus/snapclient-raop/releases/tag/v0.1.0) - 2026-12-22

First release. Plays Snapcast streams on AirPlay 2 receivers, in sync
with the other Snapcast clients.

- Discovers receivers and the snapserver automatically
- Registers each receiver as a Snapcast client, with its own group,
  stream, volume and latency
- Sends title, artist, album and album art to the receiver
- Recovers from network stalls without losing sync
- Hardened container image for linux/amd64 and linux/arm64

Tested with one receiver so far, a Denon AVR-X2800H. Receivers that need
a PIN, a password or HomeKit pairing are not supported.

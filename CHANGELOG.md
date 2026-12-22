# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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

# Requirements

This document lists what snapclient-raop must do, from the user's point of view. How it does it is
described in [SPECIFICATION.md](SPECIFICATION.md).

The keywords **must**, **should** and **may** are used as in
[RFC 2119](https://www.rfc-editor.org/rfc/rfc2119). Each requirement has an ID, so that issues,
commits and the specification can refer to it.

## Purpose

snapclient-raop plays a [Snapcast](https://github.com/badaix/snapcast) stream on AirPlay 2 receivers.
Every receiver appears in Snapcast as an ordinary client: it can be grouped, assigned a stream,
muted and given a volume like any other client, and it plays in sync with the other clients.

## Scope

In scope:

- AirPlay 2 receivers that accept a connection without a PIN, password or HomeKit pairing.
- AirPlay 1 (RAOP) receivers that need no pairing, if the AirPlay library supports them at no
  extra cost.
- One snapserver per bridge.

Out of scope for now:

- Receivers that require a PIN, a password or HomeKit access, such as Apple TV, HomePods
  restricted to the household and some TVs.
- Video, screen mirroring and URL playback.
- Controlling the Snapcast stream (play, pause, skip) from the receiver.

## Discovery and setup

- **R-1** The bridge must find AirPlay receivers on the local network on its own, without a
  device list in its configuration.
- **R-2** For each receiver found, the bridge must register a Snapcast client named after the
  receiver's AirPlay name.
- **R-3** A receiver must keep the same Snapcast client across restarts of the bridge and of the
  receiver, so that its group, stream, volume and latency settings are kept.
- **R-4** A receiver that Snapcast has not seen before must start muted, so that no receiver
  switches on before someone has chosen to use it.
- **R-5** Receivers that require a PIN, a password or HomeKit access must be skipped. The log
  must name each skipped receiver and the reason.
- **R-6** A receiver that disappears from the network must be removed after a grace period. One
  that comes back must be added again.
- **R-7** The user should be able to restrict the bridge to some receivers, or exclude some, by
  name.
- **R-8** The bridge should find the snapserver on its own if the snapserver announces itself on
  the network. Setting the snapserver's address must remain possible.
- **R-9** With discovery working, the bridge must run without any configuration.

## Playback

- **R-10** A receiver must play the stream of its Snapcast group.
- **R-11** By default, playback must be in sync with the other Snapcast clients, and stay in
  sync during long sessions (no drift).
- **R-12** If the snapserver's buffer is too small for synchronous playback on a receiver, the
  bridge must log a warning that names the buffer size needed, and play as close to sync as
  possible. Audio held up by a short stall in the network must not put the receiver out of sync
  for the rest of the session; the user must be able to have it played late instead.
- **R-13** The user must be able to turn synchronous playback off. The receiver then plays with
  as little delay as possible, behind the other clients.
- **R-14** The Snapcast client's latency setting must shift playback on that receiver, so that
  the user can correct a receiver that plays early or late.
- **R-15** Playback must have no audible gaps or clicks while the stream plays.

## Using the receiver only when needed

- **R-16** The bridge runs all the time, but must hold a session with a receiver only while that
  receiver is to play audio.
- **R-17** Muting a receiver's Snapcast client must end the session immediately. Unmuting must
  start it again if the stream is playing.
- **R-18** A session must end when the receiver's stream has been idle or digitally silent for a
  configurable time, 30 seconds by default. Setting it to 0 must turn this off.
- **R-19** A session must start again when audio returns.
- **R-20** If someone else starts AirPlay on the receiver, the bridge must give way and not take
  the receiver back until playback is started again from Snapcast (unmute or new audio).

## Metadata and volume

- **R-21** The receiver must show the title, artist and album of the current track, if Snapcast
  provides them. A track change must not interrupt playback.
- **R-22** The receiver should show the album art, if Snapcast provides it.
- **R-23** By default, the Snapcast volume of a receiver's client must control the receiver's
  volume. The user must be able to turn this off, and to set the receiver volume that a Snapcast
  volume of 100 % corresponds to, so that the receiver can never be turned up further.

## Reliability

- **R-24** The bridge must recover from lost connections to the snapserver and to receivers
  without a restart, with increasing delays between attempts.
- **R-25** A problem with one receiver must not affect playback on the others.
- **R-26** The bridge must stop cleanly on SIGTERM and end all sessions.

## Deployment and operation

- **R-27** The bridge must be published as a container image for `linux/amd64` and
  `linux/arm64` at `ghcr.io/holzhaus/snapclient-raop`.
- **R-28** The image must be hardened: no shell or package manager, a non-root numeric user, no
  capabilities, a read-only root filesystem, and no volume.
- **R-29** The image must carry an SBOM and build provenance.
- **R-30** The documented deployment uses host networking. All ports the bridge listens on must
  be above 1024.
- **R-31** All settings must be available as command-line options and as environment variables
  with the prefix `SNAPCLIENT_RAOP_`.
- **R-32** The documentation must focus on `docker` and `docker compose`.
- **R-33** The bridge must log to standard output, with a configurable level.
- **R-37** The bridge should offer an optional HTTP endpoint that reports whether it is stuck and
  needs a restart. An unreachable snapserver or receiver must not count as that.

## Quality

- **R-34** The code must pass the repository's hooks, `cargo clippy` with warnings denied, and
  the tests.
- **R-35** The logic must be tested without real devices, using fakes of the snapserver and of
  AirPlay receivers.
- **R-36** The README must say which receivers have been tested. At the start, the only tested
  receiver is a Denon AVR-X2800H.

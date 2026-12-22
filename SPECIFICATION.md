# Specification

This document describes how snapclient-raop meets the [requirements](REQUIREMENTS.md). References
such as (R-11) point to them.

Parts marked **To verify** depend on how receivers behave and still have to be checked on a real
receiver. Parts marked **Measured** were checked on the Denon AVR-X2800H in the spike of
2026-12-20 (see [Verification on hardware](#verification-on-hardware)).

## Overview

```text
                   mDNS (_airplay._tcp, _snapcast._tcp)
                                 │
                                 ▼
                         ┌───────────────┐   one shared JSON-RPC connection
                         │ DeviceManager │◄──────────────────────────────── snapserver :1705
                         └───────┬───────┘   (status, metadata, mute, idle)
                     spawn/stop  │
             ┌───────────────────┼───────────────────┐
             ▼                   ▼                   ▼
      ┌─────────────┐     ┌─────────────┐     ┌─────────────┐
      │ DeviceWorker│     │ DeviceWorker│ ... │ DeviceWorker│   one per receiver
      └──────┬──────┘     └─────────────┘     └─────────────┘
             │
             ├─ Snapcast client ◄──────────────────────────────── snapserver :1704
             │    audio chunks with timestamps, server clock, volume, latency
             ├─ Scheduler: chunk timestamp → play time on the AirPlay clock
             ├─ Encoder: resample to 44.1 kHz, encode ALAC, packetize RTP
             └─ AirPlay session ─────────────────────────────────► receiver
                  RTSP control (TCP), audio and control (UDP),
                  timing server (UDP, the receiver asks us)
```

The bridge is a single binary. Tasks run on a tokio runtime. A worker owns everything that
belongs to one receiver, so that a failure stays with that receiver (R-25).

## Libraries

| Purpose | Crate | License |
| --- | --- | --- |
| AirPlay sender: pairing, encrypted control channel, realtime audio, timing, metadata | `cidermill-airplay` | GPL-3.0-or-later |
| Snapcast audio client and server clock | `snapcast-client` | GPL-3.0-only |
| mDNS browsing | `mdns-sd` | MIT OR Apache-2.0 |
| Resampling | `rubato` | MIT |
| Runtime, CLI, logging, errors | `tokio`, `clap`, `tracing`, `anyhow` | MIT OR Apache-2.0 |

`cidermill-airplay` is sans-io: it consumes and produces bytes and opens no sockets. snapclient-raop
provides the tokio transport around it. Its blocking `std::net` wrappers are not used.

The Snapcast control client (JSON-RPC over TCP) is copied from snapcast-heos and extended.

All dependencies are pinned with `=` versions, and `Cargo.lock` is committed.

## Device lifecycle

### Discovery (R-1, R-5, R-6, R-7)

The DeviceManager browses `_airplay._tcp` with `mdns-sd`. From each announcement it reads:

- the instance name (shown as the client name in Snapcast),
- `manufacturer`, `model`, the firmware version `fv` and the AirPlay version `srcvers`, for the log
  and, except for the manufacturer, the client software in Snapcast,
- the `deviceid` TXT record (stable identifier, used for R-3),
- the addresses and port,
- the feature and status flags (`features`, `flags`/`sf`) and `pw`.

A receiver is skipped, with one log line naming it and the reason, if its flags say that it
requires a PIN, a password or HomeKit access control, or if it doesn't support audio. The exact
flag bits are taken from the AirPlay library where it exposes them. **Measured:** the Denon
announces `flags=0x4` and `acl=0` and no `pw`, and accepts transient pairing (about 0.4 s).

`SNAPCLIENT_RAOP_INCLUDE` and `SNAPCLIENT_RAOP_EXCLUDE` take comma-separated AirPlay names. If
`INCLUDE` is set, only those receivers are used. `EXCLUDE` is applied afterwards.

A receiver whose announcement is withdrawn or expires is removed if no announcement for it returns
within 5 minutes: its worker stops, its session ends and its Snapcast client disconnects. A
receiver renamed to a name that `INCLUDE`/`EXCLUDE` leave out is removed at once. Snapserver keeps
the client's settings, so a receiver that returns gets them back. Each skipped receiver is logged
once per announcement.

Receivers are identified by `deviceid`, not by name or address. A renamed receiver keeps its
client. An address change updates the worker without a restart.

### Snapcast client per receiver (R-2, R-3, R-4)

Each worker runs one `snapcast-client` instance with:

- `host_id` = the receiver's `deviceid`, so the snapserver client ID stays the same across
  restarts (R-3),
- `client_name` = what the receiver and the bridge are, as far as the receiver announces it, for
  example `Denon AVR-X2800H/p20.3.139.175 AirPlay/366.0 snapclient-raop/0.1.0 snapcast-client`.

Snapserver takes `client_name` for the name of the client software, and user interfaces show the
client's version after it. `snapcast-client` always reports its own version there, so the name ends
in that library. As the name of the client itself, user interfaces show the configured client name,
or the bridge's host name if there is none. So the worker also sets the
configured name with `Client.SetName` once the client has connected, if it is empty, or if it is
still the receiver's old AirPlay name after a rename. A name the user gave in Snapcast is kept
(R-2).

`snapcast-client` reconnects on its own, but has no timeout for connecting. If the snapserver does
not answer at all, for example while its container is replaced, an attempt would hang until the
kernel gives up after about two minutes. So the worker replaces a client that has not connected
within 10 s, not counting the client's own delay before it reconnects.

Before the worker connects, the DeviceManager looks the client up in `Server.GetStatus`. If that
fails, it retries with backoff (1 s up to 60 s) and starts no worker until it has an answer:
guessing would either mute a client the user has set up or let a new one play. If the snapserver
does not know the client, the worker treats it as new: on the first server settings it receives,
it mutes the client with `Client.SetVolume`, and only then sets the name. The client counts as
muted, and no session starts, until the server reports it muted (R-4). Settings the server sent
before it applied the mute therefore never read as someone unmuting the client. If muting fails,
it is tried again with the next settings or after a reconnect. **Measured** against snapserver
0.35: muting through the client's own `ClientInfo` is applied but not reported back, and a
`Client.SetName` makes the server send the settings again, so a mute sent that way raced the
name change and a stale report read as an unmute.

### Snapserver discovery (R-8, R-9)

If `SNAPCLIENT_RAOP_SNAPSERVER_HOST` is not set, the bridge browses `_snapcast._tcp` for the audio
port and uses `SNAPCLIENT_RAOP_SNAPSERVER_CONTROL_PORT` on the same address for control; snapserver
does not announce `_snapcast-jsonrpc._tcp` by default. It collects announcements for 3 s after the
first one. If several servers are found, it logs them and uses the first, sorted by name, so that
the choice is stable. Without a server it keeps looking and logs a hint to set the host every 30 s.
The server is chosen once at startup.

## Worker state machine

```text
             ┌──────────────── mute, idle timeout, error, shutdown ────────────────┐
             ▼                                                                     │
  ┌────────────────┐  audio and unmuted  ┌────────────┐  RECORD ok  ┌─────────┐    │
  │      Idle      │ ──────────────────► │  Starting  │ ──────────► │ Playing │ ───┘
  └────────────────┘                     └────────────┘             └─────────┘
      ▲        ▲                               │ error                   │ receiver taken over
      │        └──── retry with backoff ───────┘                         ▼
      │                                                             ┌───────────┐
      └────────────── unmute, or stream goes idle → playing ────────┤ Preempted │
                                                                    └───────────┘
```

- **Idle:** the Snapcast client is connected and receives audio, but there is no AirPlay
  session. Audio is discarded. The receiver can go to standby (R-16).
- **Starting:** connect, transient pair-setup and pair-verify, SETUP of the audio stream, prefill,
  RECORD. Errors go back to Idle and retry after 1 s, doubling up to 60 s (R-24).
- **Playing:** audio, metadata and volume are sent.
- **Preempted:** the receiver ended the session because another sender took over. The worker does
  not reconnect until the user starts playback from Snapcast again: an unmute, or the stream going
  from idle to playing (R-20). **Measured:** the Denon accepts a second sender at once; the
  first sender's next UDP packet fails with `ECONNREFUSED`. That error moves the worker to
  Preempted.

Transitions to Idle send TEARDOWN and close the connection.

Triggers:

| Event | Source | Effect |
| --- | --- | --- |
| Client muted | Snapcast server settings / `Client.OnVolumeChanged` | to Idle immediately (R-17) |
| Client unmuted | as above | Idle or Preempted → Starting, if audio is flowing |
| Stream idle | `Stream.OnUpdate` with status `idle` | starts the idle timer |
| Digital silence | every sample of every chunk exactly 0 | starts the idle timer |
| No audio chunks | no chunk for the idle timeout | to Idle |
| Idle timer expires | `SNAPCLIENT_RAOP_IDLE_TIMEOUT`, default 30 s, 0 = off | to Idle (R-18) |
| Audio returns | stream `playing`, or a non-silent chunk | Idle → Starting (R-19) |
| Group changes stream | `Group.OnStreamChanged` | metadata and idle state follow the new stream |

Silence is only counted when all samples are exactly zero. Quiet passages and fades never are.

The idle timer runs from the first moment the stream was idle or silent, or from the last chunk,
whichever is earlier; it is reset by a non-silent chunk of a stream that is not idle, and by the
stream going from `idle` to `playing`. Silence and an idle stream are not audio that starts a
session: an unmute while the stream is silent starts it with the first non-silent chunk. When
the timer expires, a session ends and a pending retry is cancelled; a Preempted worker stays
Preempted, but the next audio counts as playback started from Snapcast again (R-20). With
`SNAPCLIENT_RAOP_IDLE_TIMEOUT=0` there is no timer, every chunk counts as audio, and a Preempted
worker only plays again after an unmute.

## Timing and synchronization

### Clocks (R-11)

Every Snapcast audio chunk carries a timestamp `ts` in server time. A regular snapclient plays it
at `ts + B`, where `B` is the snapserver buffer (`buffer_ms` in the server settings), minus the
client's latency setting.

`snapcast-client` estimates the offset between its local steady clock and server time
(`SnapClient::time_provider`); server time is the steady clock plus that offset. Its timestamps
mean nothing until the first round of time synchronization is complete (`TimeSyncComplete`, about
5 s after connecting), so the worker ignores audio until then.

The AirPlay side runs on the bridge's own clock: the timing server answers the receiver with the
bridge's wall clock, and the receiver locks its playback to it. Each packet is filled with the
audio that is to be heard, in server time, when the receiver will play that packet. Drift between
the bridge's clock and the server's is corrected there, frame by frame, so there is no need to
answer the receiver with server time.

### Scheduling

AirPlay realtime audio is sent ahead of time. Sync packets on the control channel tell the
receiver which RTP timestamp is to be played at which clock time. The send-ahead `L` must be at
least what the receiver needs to buffer. The receiver adds a fixed 0.25 s on top of the latency
the sync packets declare.

**Measured:** the Denon reports no latency in its SETUP reply. Audio plays at the declared
latency + 0.28 s (the 0.25 s plus about 30 ms of output delay), constant to ±2 ms within a session
and to about ±30 ms across sessions (the limit of the measurement). With a declared latency of 0,
playback was unreliable. snapclient-raop therefore declares `L` = 1 s; the receiver-specific rest is
corrected with the client's latency setting (R-14).

For each chunk:

```text
play_time = ts + B − client_latency          (same as a regular snapclient, R-14)
send_time = play_time − L − 0.25 s
```

The session keeps the audio by `play_time`. A sync packet names the RTP time of the next packet
as playing, minus the declared latency, at the NTP time given with it; snapclient-raop gives the
time that packet is due, not the current time, or the receiver would place all audio early by up to
a packet (**measured** on loopback: 4.6 ms). A packet due at local time `t` is therefore heard at
`t + L + 0.25 s`, and it is filled with the audio whose `play_time` is that, converted to server
time. The read position follows: within 0.1 ms it is left alone, up to 5 ms it moves by one frame
per packet (a frame is repeated or skipped), and beyond that it jumps. Audio missing at its time
plays as silence. Sync packets are sent once per second, as AirPlay senders do.

**Measured** against `cidermill-airplay`'s receiver on loopback: a marked frame is heard within
±0.02 ms of its `play_time`.

If `send_time` lies in the past when a chunk arrives, the chunk is late (R-12). That happens for
two reasons: `B` is too small for `L`, and then every chunk is late, or a stall in the network
holds chunks up for a moment. `SNAPCLIENT_RAOP_LATE_AUDIO` chooses what the bridge does:

- `skip` (default): the chunk keeps its `play_time`. The timeline plays the part of it that is
  still in time and silence for the rest, so a stall is a short dropout and the receiver stays in
  sync. When the chunks arrive in time again, the bridge logs how late the latest one was. If
  chunks keep arriving late for 1 s of audio, `B` is too small, and the bridge does as with
  `ignore`.
- `ignore`: everything from that chunk on plays later by as much as needed plus 200 ms of
  headroom, until the session ends. The receiver plays silence for as long as the shift, a longer
  dropout than with `skip`.
- `adjust-tempo`: like `ignore`, but while chunks arrive with more than 100 ms of headroom, each
  one plays 0.2 % shorter (`pace` 0.998), and the next one starts that much earlier, until the
  shift is gone. The timeline reads such a chunk faster, interpolating linearly between frames,
  so the tempo and pitch rise by 0.2 % (3.5 cents) without clicks. A shift of 325 ms takes
  about 160 s to catch up. With a buffer too small, it catches up only as far as leaves 100 ms
  of headroom.

When it plays later, the bridge logs once per session that the buffer must be at least
`L + 0.25 s + 200 ms`, so 1.45 s with the default `L`, plus the client's latency setting.

**Measured** on 2026-12-21 over Wi-Fi with power saving on, with a buffer of 1500 ms: chunks
arrived 5–70 ms after their timestamp, but every one or two minutes a stall held them up to
375–470 ms, so beyond the 250 ms the buffer leaves. With `ignore`, each such stall put the Denon
audibly behind the other clients for the rest of the session.
With `skip`, the Denon stayed in sync with a snapclient for 6½ minutes of
house music; the log showed three skips of chunks up to 5 ms late, and no dropout was heard.
With `adjust-tempo`, a stall shifted the Denon by 283 ms, with 284 ms of silence in the timeline
at that moment, and it had caught up 151 s later.

With `SNAPCLIENT_RAOP_SYNC=false` (R-13), the offset from `ts` to `play_time` is fixed when a
session's audio begins, so that the first audio is heard `L + 0.25 s + 200 ms` after it arrived, and
the audio stays continuous from there, independent of the snapserver buffer.

`client_latency` is the Snapcast client's latency setting from the server settings, so it can be
changed in any Snapcast UI.

### Audio path (R-15)

1. `snapcast-client` delivers interleaved `f32` frames with their timestamp.
2. If the stream is not 44.1 kHz, the worker resamples it to 44.1 kHz stereo with `rubato`.
   Resampler latency is subtracted from `play_time`. Mono is duplicated to stereo. More than two
   channels are not supported and are logged.
3. Frames are cut into packets of 352 frames, converted to 16-bit, encoded as ALAC (LPCM if the
   receiver does not accept ALAC) and encrypted by the AirPlay library.
4. Packets are placed by their `play_time`, so a gap in the Snapcast timestamps (dropped chunks)
   plays as silence of the same length and RTP time and server time stay aligned. A chunk that
   does not continue where the previous one ended restarts the conversion.

**Measured:** the Denon accepts realtime ALAC at 44.1 kHz, 16 bit, stereo (stream type 96). LPCM
was not tried.

## Metadata (R-21, R-22)

A control connection of its own follows the status (`idle` or not, for the idle timer) and the
stream properties of every stream (`Server.GetStatus` on connect, then `Stream.OnProperties` and
`Stream.OnUpdate`): `title`, `artist` (list, joined with ", "), `album` and `artUrl`. It also
follows which group plays which stream (`Group.OnStreamChanged`, `Server.OnUpdate`); for
notifications that do not say enough, such as a client that connects, it asks for the whole status
again. Each client gets the metadata of its group's stream. The connection is retried with backoff
(1 s, doubling up to 60 s).

While a session is playing, changes are sent as now-playing metadata in the running session,
without restarting audio. A session that starts sends what is playing with its first audio
packet. A stream without title, artist and album sends nothing at the start of a session.
When title, artist and album are cleared while a session runs, it sends empty now-playing
metadata, so that the receiver does not keep showing the last track. Album art is fetched from
`artUrl` when it changes (http only, at most 1 MiB, 5 s timeout, JPEG or PNG by content) and
sent as `SET_PARAMETER` with the image's content type and the same `RTP-Info` header. Snapserver
serves the art of its streams over its own HTTP server, so plain HTTP covers it; HTTPS would need
a TLS library in the static binary and is not supported. Art that cannot be fetched is skipped
and logged at debug level. When `artUrl` changes, art already sent is removed with a
`SET_PARAMETER` of `Content-Type: image/none` and an empty body, the AirPlay way to clear it,
before the new art is fetched. **To verify:** that the Denon clears its display and art this
way.

Metadata is sent as `SET_PARAMETER` with `Content-Type: application/x-dmap-tagged` and an
`RTP-Info: rtptime=<RTP time of the next packet>` header, after the first audio packet.
**Measured:** the Denon answers 400 without the header and 200 with it; title, artist and album
(including non-ASCII text) then appear in the HEOS now-playing data, and a change applies within
about 2 s without interrupting audio. `cidermill-airplay`'s `push_now_playing` sends no
`RTP-Info`, so snapclient-raop builds this request itself until the library supports it (proposed
upstream). A refused request is logged once per session as a warning and does not end the
session. **Measured:** the Denon's front display only shows "AirPlay"; the metadata shows in the
HEOS app. **To verify:** album art.

## Volume (R-23)

Volume sync is on by default and can be turned off with `SNAPCLIENT_RAOP_SYNC_VOLUME=false`.

The Snapcast volume of the client (0–100 %) is first scaled to 0–`SNAPCLIENT_RAOP_SYNC_VOLUME_MAX` %
(default 100, range 1–100), as in snapcast-heos. The result is mapped to the AirPlay volume
(−30 to 0 dB), linear in dB. 0 % is sent as AirPlay mute (−144). Mute itself ends the session
instead (R-17).

**Measured:** the Denon maps the AirPlay volume linearly onto its own scale, about 4 HEOS steps per
dB (−25 dB gave HEOS volume 20, −22 dB gave 32).

A new client starts at Snapcast's default of 100 %, so the first unmute sets the receiver to
`SNAPCLIENT_RAOP_SYNC_VOLUME_MAX`. The README recommends a safe value. The volume is sent right
after SETUP, before the first audio packet, so that the receiver never plays at its previous volume.

## Configuration (R-31, R-33)

Every option is a command-line flag and an environment variable.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SNAPCLIENT_RAOP_SNAPSERVER_HOST` | discovered | Snapserver address |
| `SNAPCLIENT_RAOP_SNAPSERVER_PORT` | `1704` | Snapserver audio port |
| `SNAPCLIENT_RAOP_SNAPSERVER_CONTROL_PORT` | `1705` | Snapserver JSON-RPC port |
| `SNAPCLIENT_RAOP_INCLUDE` | all | Comma-separated AirPlay names to use |
| `SNAPCLIENT_RAOP_EXCLUDE` | none | Comma-separated AirPlay names to skip |
| `SNAPCLIENT_RAOP_SYNC` | `true` | Play in sync with the other Snapcast clients |
| `SNAPCLIENT_RAOP_LATE_AUDIO` | `skip` | Audio that arrives too late: `skip` it, `ignore` that it is late, or `adjust-tempo` to catch up |
| `SNAPCLIENT_RAOP_IDLE_TIMEOUT` | `30` | Seconds of idle stream or silence before a session ends, 0 = never |
| `SNAPCLIENT_RAOP_SYNC_VOLUME` | `true` | Apply the Snapcast volume to the receiver |
| `SNAPCLIENT_RAOP_SYNC_VOLUME_MAX` | `100` | Receiver volume in percent that a Snapcast volume of 100 % is mapped to |
| `SNAPCLIENT_RAOP_HEALTH_PORT` | off, `18081` in the image | Port for `GET /healthz`, 0 = off |
| `SNAPCLIENT_RAOP_HEALTH_BIND` | `127.0.0.1` | IP address for `GET /healthz`, `0.0.0.0` = all interfaces |
| `SNAPCLIENT_RAOP_LOG` | `info` | Log filter in `tracing` syntax |

Booleans accept `true`/`false`, `1`/`0`, `yes`/`no` and `on`/`off`.

## Health (R-37)

With `SNAPCLIENT_RAOP_HEALTH_PORT` set, as in the container image, the bridge answers `GET /healthz` over HTTP: 200, or 503
with the names of the stuck loops. Discovery, the DeviceManager and every worker beat every 5 s from
within their main loop, and count as stuck after 60 s without a beat, which is longer than their
slowest step takes. A loop that ends other than by being stopped keeps its heartbeat, so it counts
as stuck too, and so does a worker whose Snapcast client crashed. Connection problems do not stop
the loops: the bridge retries those itself (R-24), and a restart would not help.

## Networking (R-30)

The documented deployment uses host networking: mDNS multicast does not reach a container on a
bridge network, and receivers connect back to the bridge for timing.

| Traffic | Direction | Port |
| --- | --- | --- |
| mDNS | multicast | 5353/udp |
| Snapcast audio and control | out | 1704/tcp, 1705/tcp |
| RTSP control | out | receiver's AirPlay port (usually 7000/tcp) |
| Audio, control | out (+ replies) | ephemeral udp |
| Timing requests from the receiver | in | ephemeral udp, one per session |
| Event channel from the receiver | in | ephemeral tcp, one per session |
| Health requests, if enabled | in | configured, tcp |

All other ports the bridge listens on are ephemeral, so above 1024. PTP timing (ports 319 and 320) is
not used.

## Container image (R-27, R-28, R-29)

- Multi-stage build. The runtime is `gcr.io/distroless/cc-debian13` (or `static` if the binary is
  fully static), pinned by digest. Renovate updates the digests.
- User `65532:65532`, no shell, no package manager, no setuid files.
- Runs with `--read-only --cap-drop ALL --security-opt no-new-privileges` and needs no volume
  and no writable directory.
- Built for `linux/amd64` and `linux/arm64` in GitHub Actions and pushed to
  `ghcr.io/holzhaus/snapclient-raop` with an SBOM and provenance attestation. CI runs the image once
  with all restrictions before pushing.
- The `HEALTHCHECK` needs no shell: it is the subcommand `healthcheck` of the binary, which asks
  the health endpoint. Without a health port it succeeds, as there is nothing to check.

## Continuous integration

GitHub Actions:

- `rust.yml`: `cargo fmt --check`, `cargo clippy --locked --workspace --all-features
  --all-targets -- -D warnings`, `cargo test --locked`.
- `prek.yml`: `prek run --all-files`.
- `docker.yml`: build, restricted test run, push on `main` and tags.

Actions are pinned by commit SHA and checked by zizmor. Renovate updates them.

## Testing (R-34, R-35)

- Unit tests for the scheduler (timestamp mapping, buffer too small, latency setting, gaps),
  silence and idle detection, volume mapping, TXT record parsing, include/exclude.
- The worker state machine (`Playback`) and the idle timer have unit tests of their own.
- Integration tests run `cidermill-airplay`'s receiver on loopback as a fake AirPlay receiver,
  and check pairing, the timeline position of the received audio, metadata, volume and teardown.
- A fake snapserver on loopback speaks the binary protocol (built on `snapcast-proto`) and
  JSON-RPC, and plays a tone, digital silence or nothing. Worker tests run a receiver's whole
  worker between it and the fake receiver: new-client muting and naming, unmute and mute, volume,
  metadata, the idle timeout for silence, an idle stream and missing chunks, a timeout of 0,
  takeover by another sender, a server that does not answer, and shutdown. The client needs about 5 s of time sync before
  audio flows, and the AirPlay side runs on threads, so these tests run in real time, in
  parallel.
- No test talks to devices on the network.

## Verification on hardware

These are checked on the Denon AVR-X2800H (firmware p20.3.139.175), each time only with the
owner's approval for that session. Results of the spike of 2026-12-20, made with a test program on
`cidermill-airplay` 0.8.1 and a microphone:

1. Transient pairing: works. The flags show that no PIN or password is needed.
2. Formats and send-ahead: realtime ALAC works; a declared latency of at least 1 s is needed.
3. Metadata: works with the `RTP-Info` header (see [Metadata](#metadata-r-21-r-22)). The front
   display only shows "AirPlay"; title, artist and album show in the HEOS app. Album art not
   checked yet.
4. Start and TEARDOWN: from standby the receiver switches itself on and to input NET, but the
   first audio is heard only after about 13 s, so the start of a stream is lost. After TEARDOWN
   it stays on, on input NET; it neither returns to the previous input nor goes to standby.
5. Takeover: see the Preempted state.
6. Synchronization: the delay is deterministic (see [Scheduling](#scheduling)). Still to do: a
   comparison against a regular snapclient, and a run of an hour for drift.

Results of snapclient-raop itself on 2026-12-21, with snapserver 0.35.0 playing Navidrome's jukebox,
a buffer of 1000 ms and `SNAPCLIENT_RAOP_SYNC_VOLUME_MAX=20`:

- A session starts about 0.3 s after the stream starts playing, and ends within 50 ms of a mute.
  An unmute while the stream is idle starts none (R-17, R-19).
- Snapcast volumes of 50 % and 75 % gave HEOS volumes 12 and 18, as mapped (R-23).
- Title, artist and album reach the HEOS now-playing data, also at a track change, which does not
  restart the session (R-21). No album art: the stream's `artUrl` was `https`, which snapclient-raop
  does not fetch.
- 30 s after the stream went idle, the session ended; it started again when audio returned
  (R-18, R-19).
- When another sender took over, the bridge gave way and stayed away while the stream played on.
  Audio after the stream was idle for the timeout took the receiver back (R-20).
- The log warned that the audio plays about 0.5 s late, as expected with this buffer (R-12).
  Synchronization against other clients was therefore not compared.

Consequences: the snapserver buffer must be at least about 1.5 s for synchronous playback, and
`SNAPCLIENT_RAOP_IDLE_TIMEOUT` should not be so short that pauses repeatedly wake the receiver from
standby.

## Open points

- `RTP-Info` support for metadata in `cidermill-airplay`, proposed upstream. snapclient-raop
  switches to it once released.
- Whether snapclient-raop should put a Denon back to standby after a session, which would need
  Denon-specific commands outside AirPlay.

Resolved: the timing server does not need to answer with the Snapcast server time (see
[Clocks](#clocks-r-11)); `cidermill-airplay`'s `TimingServer::start_on` would allow it.

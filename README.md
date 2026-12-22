# snapclient-raop

Play [Snapcast](https://github.com/badaix/snapcast) streams on AirPlay 2 receivers, such as AV
receivers and wireless speakers, in sync with the other Snapcast clients.

snapclient-raop finds AirPlay 2 receivers on the network and registers each of them as a
Snapcast client. In Snapcast, a receiver can then be grouped, assigned a stream, muted and given a
volume like any other client.

To play from an AirPlay device into Snapcast instead, use snapserver's `airplay` source.

> [!WARNING]
> snapclient-raop is new and has only been tested with one receiver. Expect rough edges, and please
> [report problems](https://github.com/Holzhaus/snapclient-raop/issues).

## Features

- Receivers are discovered automatically, and so is the snapserver if it announces itself. No
  configuration is needed.
- Each receiver keeps its Snapcast client across restarts, so its group, stream, volume and
  latency settings are kept. A receiver that Snapcast has not seen before starts muted.
- Playback is in sync with the other Snapcast clients, without drift. The client's latency
  setting in Snapcast corrects a receiver that plays early or late.
- Title, artist, album and album art are sent to the receiver. Where they show depends on the
  receiver; see [Supported receivers](#supported-receivers).
- A receiver is only used while it plays. Muting its Snapcast client ends the session at once; a
  stream that stays idle or silent ends it after 30 seconds. It starts again when audio returns.
- If someone else starts AirPlay on a receiver, snapclient-raop gives way until playback is started
  again from Snapcast.
- The Snapcast volume controls the receiver, up to a configurable maximum.
- A hardened container image for `linux/amd64` and `linux/arm64`.

### Supported receivers

Any AirPlay 2 receiver that accepts a connection without a PIN, password or HomeKit pairing should
work. Others, such as an Apple TV or a HomePod restricted to the household, are skipped, and the
log says which ones and why.

Tested so far:

| Receiver | Firmware | Notes |
| --- | --- | --- |
| Denon AVR-X2800H | p20.3.139.175 | Takes about 13 s to play from standby. Stays on after a session. The front display only shows "AirPlay"; title, artist and album show in the HEOS app. |

If you have tried another receiver, please [open an issue](https://github.com/Holzhaus/snapclient-raop/issues)
or a pull request to add it here.

## Installation

### Requirements

- A Linux host on the same network as the receivers, with Docker (recommended) or a
  Rust toolchain.

- A snapserver reachable from that host.

- For synchronous playback, a snapserver buffer of **at least 1500 ms**. AirPlay receivers need
  more time to buffer than a regular snapclient. Set it in the `[stream]` section of
  `snapserver.conf` and restart snapserver:

  ```ini
  [stream]
  buffer = 1500
  ```

  With a smaller buffer, snapclient-raop logs the size it needs and plays as close to sync as it
  can. If you cannot change the buffer, set `SNAPCLIENT_RAOP_SYNC=false` instead (see
  [Configuration](#configuration)).

In a container, snapclient-raop must use **host networking**. It finds receivers and the snapserver
with mDNS, which does not reach a container on a bridge network, and the receivers connect back to
it during a session. No ports need to be published.

The image is `ghcr.io/holzhaus/snapclient-raop`. The `0.1` tag gets all 0.1.x releases; `main` is
built from the latest commit and may be unstable.

### Docker Compose

Create a `compose.yaml`:

```yaml
services:
  snapclient-raop:
    image: ghcr.io/holzhaus/snapclient-raop:0.1
    container_name: snapclient-raop
    restart: unless-stopped
    network_mode: host
    read_only: true
    cap_drop:
      - ALL
    security_opt:
      - no-new-privileges:true
    environment:
      # A new receiver starts at a Snapcast volume of 100 %. Keep this low until you know how
      # loud your receivers get.
      SNAPCLIENT_RAOP_SYNC_VOLUME_MAX: "50"
      # Only needed if the snapserver does not announce itself with mDNS:
      # SNAPCLIENT_RAOP_SNAPSERVER_HOST: "192.168.1.10"
```

Start it and follow the log:

```sh
docker compose up -d
docker compose logs -f snapclient-raop
```

If snapserver also runs in a container on the same host, it can go in the same `compose.yaml`.
Give it host networking too, so that its mDNS announcement reaches snapclient-raop and the
snapclients.

### Docker

```sh
docker run -d --name snapclient-raop \
  --restart unless-stopped \
  --network host \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -e SNAPCLIENT_RAOP_SYNC_VOLUME_MAX=50 \
  ghcr.io/holzhaus/snapclient-raop:0.1
```

### Cargo

With a current stable Rust toolchain, snapclient-raop can also be installed from
[crates.io](https://crates.io/crates/snapclient-raop):

```sh
cargo install --locked snapclient-raop
SNAPCLIENT_RAOP_SYNC_VOLUME_MAX=50 snapclient-raop
```

### First steps

1. Start snapclient-raop and check the log. Each receiver it finds appears as a new client in
   Snapcast, named after the receiver's AirPlay name.
2. New receivers start muted, so nothing plays until you choose to. Unmute a receiver's client in
   a Snapcast app, such as Snapweb, and it starts playing the stream of its group.
3. If a receiver plays early or late compared to your other clients, change the latency of its
   client in Snapcast.

### Updating

```sh
docker compose pull && docker compose up -d
```

If you installed it with Cargo, run the `cargo install` command again and restart
snapclient-raop.

## Configuration

snapclient-raop needs no configuration. Every option can be set as an environment variable or as a
command-line option; `docker run --rm ghcr.io/holzhaus/snapclient-raop:0.1 --help` lists them all.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SNAPCLIENT_RAOP_SNAPSERVER_HOST` | discovered | Hostname or IP address of the snapserver |
| `SNAPCLIENT_RAOP_SNAPSERVER_PORT` | `1704` | Stream port of the snapserver |
| `SNAPCLIENT_RAOP_SNAPSERVER_CONTROL_PORT` | `1705` | JSON-RPC control port of the snapserver |
| `SNAPCLIENT_RAOP_INCLUDE` | all | Comma-separated AirPlay names of the receivers to use |
| `SNAPCLIENT_RAOP_EXCLUDE` | none | Comma-separated AirPlay names of receivers to skip |
| `SNAPCLIENT_RAOP_SYNC` | `true` | Play in sync with the other Snapcast clients |
| `SNAPCLIENT_RAOP_LATE_AUDIO` | `skip` | What to do with audio that arrives too late: `skip`, `ignore` or `adjust-tempo` |
| `SNAPCLIENT_RAOP_IDLE_TIMEOUT` | `30` | Seconds of idle or silent stream before a session ends, `0` = never |
| `SNAPCLIENT_RAOP_SYNC_VOLUME` | `true` | Apply the Snapcast volume to the receiver |
| `SNAPCLIENT_RAOP_SYNC_VOLUME_MAX` | `100` | Receiver volume in percent that a Snapcast volume of 100 % maps to |
| `SNAPCLIENT_RAOP_HEALTH_PORT` | `18081` in the container image, else off | Port of the health endpoint, `0` = off |
| `SNAPCLIENT_RAOP_HEALTH_BIND` | `127.0.0.1` | IP address the health endpoint listens on, `0.0.0.0` = all interfaces |
| `SNAPCLIENT_RAOP_LOG` | `info` | Log filter, for example `debug` or `snapclient_raop=debug,info` |

Booleans accept `true`/`false`, `1`/`0`, `yes`/`no` and `on`/`off`.

Notes:

- **Receiver names** in `SNAPCLIENT_RAOP_INCLUDE` and `SNAPCLIENT_RAOP_EXCLUDE` must match the
  AirPlay name exactly, including case, for example `SNAPCLIENT_RAOP_INCLUDE=Living Room,Kitchen`.
  The exclude list is applied after the include list.

- **Volume:** a Snapcast volume of 0–100 % is scaled to 0–`SNAPCLIENT_RAOP_SYNC_VOLUME_MAX` % of the
  receiver's volume. Because a new client starts at 100 %, the first unmute of a new receiver sets
  it to this maximum. Start with a low value such as 50 and raise it if needed. With
  `SNAPCLIENT_RAOP_SYNC_VOLUME=false`, snapclient-raop never changes the receiver's volume.

- **Idle timeout:** some receivers take several seconds to wake from standby, and the start of
  the audio is lost while they do. Do not set the timeout so short that short pauses keep waking
  the receiver.

- **Late audio:** a stall in the network, common on Wi-Fi, can hold audio up for longer than
  the snapserver buffer leaves. `SNAPCLIENT_RAOP_LATE_AUDIO` sets what happens then:
  - `skip` leaves the late audio out: a short dropout, after which the receiver is still in sync.
  - `ignore` plays it late: a longer dropout, after which the receiver stays behind the other
    clients until its session ends.
  - `adjust-tempo` plays it late too, then plays slightly faster, too little to hear, until the
    receiver is back in sync.

  Audio that keeps arriving too late, because the buffer is too small, is played late in every
  mode.

- **Without sync** (`SNAPCLIENT_RAOP_SYNC=false`), receivers play as soon as possible, behind the
  other clients. Use this if you only play to AirPlay receivers, or cannot raise the snapserver
  buffer.

- **Health endpoint:** `GET /healthz` answers `200`, or `503` if snapclient-raop is stuck and needs
  a restart. A snapserver or receiver that cannot be reached does not count. The container image
  uses it for its health check, which `docker ps` shows; Docker does not restart an unhealthy
  container on its own. In Kubernetes, use it for a liveness probe. It only listens on `127.0.0.1`
  by default. Set `SNAPCLIENT_RAOP_HEALTH_BIND` to `0.0.0.0` for all interfaces, which with host
  networking are those of the host. If port 18081 is taken on the host, set another
  `SNAPCLIENT_RAOP_HEALTH_PORT`.

## Troubleshooting

For a more detailed log, set `SNAPCLIENT_RAOP_LOG=snapclient_raop=debug,info`.

- **No receivers are found:** check that the container uses host networking and that mDNS
  (UDP port 5353) is not blocked between the host and the receivers. A receiver that needs a PIN,
  a password or HomeKit access is skipped; the log says so.
- **snapclient-raop does not find the snapserver:** set `SNAPCLIENT_RAOP_SNAPSERVER_HOST`.
- **A receiver plays out of sync:** check the log for a warning about the snapserver buffer, then
  adjust the client's latency in Snapcast. Log lines about skipped audio point to stalls in the
  network: use a wired connection for snapclient-raop if you can, or a larger snapserver buffer.
- **A receiver disappeared from Snapcast:** a receiver that leaves the network is removed after
  five minutes, and added again when it comes back, with the same settings.
- **No album art on the receiver:** art is only fetched over plain HTTP. snapserver serves it from
  its own HTTP server (port 1780) and builds the URL from `url_prefix` in the `[http]` section of
  `snapserver.conf`, so that URL must start with `http://` and be reachable from snapclient-raop.
  The detailed log names the art URL and why it was skipped.

## License and disclaimer

snapclient-raop is licensed under the GNU General Public License, version 3. See
[LICENSE.md](LICENSE.md).

snapclient-raop is an independent project. It is not affiliated with, endorsed or sponsored by
Apple Inc. or the Snapcast project. AirPlay is a trademark of Apple Inc., registered in the U.S.
and other countries.

snapclient-raop was developed with the help of AI (Claude Opus 5.5).

Contributions are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md).

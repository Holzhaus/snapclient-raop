# snapclient-raop

Play a [Snapcast](https://github.com/badaix/snapcast) stream on AirPlay 2 receivers, in sync with
the other Snapcast clients.

snapclient-raop finds AirPlay 2 receivers on the network and registers each of them as a
Snapcast client. In Snapcast, a receiver can then be grouped, assigned a stream, muted and given a
volume like any other client.

The name says what it is: a Snapcast client that plays over RAOP, the audio protocol of AirPlay.
It speaks AirPlay 2, which is needed to pair with current receivers, and sends Snapcast's audio
to them. It does not receive AirPlay; for that, use snapserver's `airplay` source.

> [!WARNING]
> snapclient-raop is new and has only been tested with one receiver. Expect rough edges, and please
> report problems.

## Features

- Receivers are discovered automatically, and so is the snapserver if it announces itself. No
  configuration is needed.
- Each receiver keeps its Snapcast client across restarts, so its group, stream, volume and
  latency settings are kept. A receiver that Snapcast has not seen before starts muted.
- Playback is in sync with the other Snapcast clients, without drift. The client's latency
  setting in Snapcast corrects a receiver that plays early or late.
- Title, artist, album and album art are shown on the receiver.
- A receiver is only used while it plays. Muting its Snapcast client ends the session at once; a
  stream that stays idle or silent ends it after 30 seconds. It starts again when audio returns.
- If someone else starts AirPlay on a receiver, snapclient-raop gives way until playback is started
  again from Snapcast.
- The Snapcast volume controls the receiver, up to a configurable maximum.
- A hardened container image for `linux/amd64` and `linux/arm64`.

## Supported receivers

Only receivers that accept a connection without a PIN, password or HomeKit pairing are supported.
Others, such as an Apple TV or a HomePod restricted to the household, are skipped, and the log
says which ones and why.

Tested receivers:

| Receiver | Firmware | Notes |
| --- | --- | --- |
| Denon AVR-X2800H | p20.3.139.175 | Takes about 13 s to play from standby. Stays on after a session. The front display only shows "AirPlay"; title, artist and album show in the HEOS app. |

If you have tried another receiver, please open an issue or a pull request to add it here.

## Requirements

- A Linux host on the same network as the receivers, with Docker.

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

## Deployment

snapclient-raop must use **host networking**. It finds receivers and the snapserver with mDNS, which
does not reach a container on a bridge network, and the receivers connect back to it during a
session. It only listens on ephemeral ports above 1024, so no port has to be published and it needs
no privileges.

The image is `ghcr.io/holzhaus/snapclient-raop`. Until the first release, use the `main` tag, which
is built from the latest commit on the main branch.

### Docker Compose

Create a `compose.yaml`:

```yaml
services:
  snapclient-raop:
    image: ghcr.io/holzhaus/snapclient-raop:main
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
  ghcr.io/holzhaus/snapclient-raop:main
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

snapclient-raop stops cleanly on `SIGTERM` and ends all sessions, so `docker stop` and
`docker compose down` leave no receiver busy.

## Configuration

snapclient-raop needs no configuration. Every option can be set as an environment variable or as a
command-line option; `docker run --rm ghcr.io/holzhaus/snapclient-raop:main --help` lists them all.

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
  the snapserver buffer leaves. With `SNAPCLIENT_RAOP_LATE_AUDIO=skip`, that audio is left out: a
  short dropout, after which the receiver is still in sync. With `ignore`, it is played late: the
  receiver pauses for as long as it falls behind, the lateness plus 200 ms of headroom, and stays
  behind the other clients until its session ends. With `adjust-tempo`, it pauses the same way,
  then plays 0.2 % faster until it is back in sync: about 2.5 minutes for a pause of 300 ms. The
  change in pitch is too small to hear. `skip` gives the shortest dropouts. Audio that keeps
  arriving too late, because the buffer is too small, is played late in every mode.
- **Without sync** (`SNAPCLIENT_RAOP_SYNC=false`), receivers play as soon as possible, behind the
  other clients. Use this if you only play to AirPlay receivers, or cannot raise the snapserver
  buffer.
- **Album art** is only fetched over plain HTTP. snapserver serves the art of its streams over its
  own HTTP server (port 1780) and builds the URLs from its `url_prefix` setting in the `[http]`
  section, so that URL must be `http://` and reachable from snapclient-raop. Art at an `https://`
  URL is skipped; title, artist and album are still shown.

## Troubleshooting

- **No receivers are found:** check that the container uses host networking and that mDNS
  (UDP port 5353) is not blocked between the host and the receivers. A receiver that needs a PIN,
  a password or HomeKit access is skipped; the log says so.
- **snapclient-raop does not find the snapserver:** set `SNAPCLIENT_RAOP_SNAPSERVER_HOST`.
- **A receiver plays out of sync:** check the log for a warning about the snapserver buffer, then
  adjust the client's latency in Snapcast. Log lines about skipped audio point to stalls in the
  network: use a wired connection for snapclient-raop if you can, or a larger snapserver buffer.
- **A receiver disappeared from Snapcast:** a receiver that leaves the network is removed after
  five minutes, and added again when it comes back, with the same settings.
- **No album art on the receiver:** with `SNAPCLIENT_RAOP_LOG=snapclient_raop=debug,info`, the log
  names the art URL and why it was skipped. Check that it starts with `http://` and that
  snapclient-raop can reach it; see the note on album art under [Configuration](#configuration).
- **More detail:** set `SNAPCLIENT_RAOP_LOG=snapclient_raop=debug,info`.

## How it works

What snapclient-raop must do is described in [REQUIREMENTS.md](REQUIREMENTS.md), and how it does it
in [SPECIFICATION.md](SPECIFICATION.md).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

snapclient-raop is licensed under the GNU General Public License, version 3. See
[LICENSE.md](LICENSE.md).

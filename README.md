# snapplay

Play a [Snapcast](https://github.com/badaix/snapcast) stream on AirPlay 2 receivers, in sync with
the other Snapcast clients.

snapplay finds AirPlay 2 receivers on the network and registers each of them as a Snapcast client.
In Snapcast, a receiver can then be grouped, assigned a stream, muted and given a volume like any
other client. The receiver plays in sync with the other clients and shows the current track.

> [!WARNING]
> This project is at the very beginning and does not play audio yet. What it is going to do is
> described in [REQUIREMENTS.md](REQUIREMENTS.md), and how in
> [SPECIFICATION.md](SPECIFICATION.md).

## Planned features

- Receivers are discovered automatically; no configuration is needed.
- Playback is in sync with the other Snapcast clients, without drift.
- Title, artist and album are shown on the receiver.
- A receiver is only used while it plays: muting its Snapcast client, or a stream that stays idle
  or silent, ends the session.
- The Snapcast volume controls the receiver, up to a configurable maximum.
- A hardened container image for `linux/amd64` and `linux/arm64`.

Only receivers that accept a connection without a PIN, password or HomeKit pairing are supported.
The only receiver tested so far is a Denon AVR-X2800H.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

snapplay is licensed under the GNU General Public License, version 3. See
[LICENSE.md](LICENSE.md).

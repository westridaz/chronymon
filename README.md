# chronymon

Records chronyd's tracking and source statistics in SQLite and charts
them in a browser.

![Live: six hours of offset, frequency and skew](docs/images/web-live.png)

| Sources | Refclocks |
| - | - |
| ![Sources: each source, and their offsets, delays and frequencies](docs/images/web-sources.png) | ![Refclocks: a PPS on a PTP pin flapping, then its pulses and the GPS receiver's fix lost, shaded across its charts](docs/images/web-refclocks.png) |
| **Temperature** | **Fitting tempcomp** |
| ![Temperature: the clock's frequency against the temperature, with linear and quadratic fits](docs/images/web-temperature.png) | ![Fit tempcomp: linear and quadratic tempcomp lines for chrony.conf](docs/images/web-temperature-fit.png) |
| **Distribution** | **Traffic** |
| ![Distribution: a histogram and percentiles of the offset](docs/images/web-distribution.png) | ![Traffic: NTP requests received, responses sent and dropped, and requests to sources](docs/images/web-traffic.png) |
| **GPS** | **Health** |
| ![GPS: the satellites in their orbits around the Earth, the sky seen from the antenna, a card per satellite, and the fix](docs/images/web-gps.png) | ![Health: the NTP Pool score, availability, and the host](docs/images/web-health.png) |

![Kiosk: the clock's state and the time in large type, sources, events and a day of charts](docs/images/web-kiosk.png)

![Kiosk with gpsd stopped: COASTING, gpsd down, the panel edged red](docs/images/web-kiosk-gpsd-stopped.png)

Synthetic data; `make screenshots` retakes them.

## Installing

Installing the Debian package is the easiest way.  One package,
`chronymon`, carries both programs and starts both.  Take the amd64 or
arm64 `.deb` from this fork's
[releases](https://github.com/westridaz/chronymon/releases):

    sudo apt install ./chronymon_<version>_arm64.deb

This is Fournine's fork of
[chronymon](https://github.com/charlieh0tel/chronymon), with GPS, Servers (other NTP appliances beside this one), Traffic
and Health pages, clients by country, a public view for the internet,
Prometheus metrics and more; its releases are
GitHub pre-releases, not in the upstream APT repository.

To build the package yourself, with
[cargo-deb](https://github.com/kornelski/cargo-deb):

    cargo install cargo-deb
    cargo build --release --workspace
    cargo deb --no-build -p chronymond   # target/debian/chronymon_*.deb

### CenterClick appliances, in Docker

An NTP appliance chronymond cannot run on, such as CenterClick's NTP250,
NTP370 or NTP390, gets a dashboard of its own: chronymon's Live,
Sources, GPS, Traffic and Health pages, from what the appliance's web
interface serves (`/json` every 30 s, its NTP Details page every
minute, `/clientsjson` every hour).  One container
an appliance, from the published image
`ghcr.io/westridaz/chronymon`, amd64 and arm64.  Copy
[`docker/compose.yml`](docker/compose.yml) to the Docker host, set each
appliance's address, then:

    docker compose up -d

It serves ntp1's dashboard on port 7123, ntp2's on 8123 and ntp3's on
9123, each keeping its history in a volume of its own
([watching an appliance](docs/how-it-works.md#watching-an-appliance)).

## Setting up

1. Have chronyd write the logs chronymon reads: refclock and
   temperature compensation samples, every measurement, and the
   history from before chronymond ran
   ([chronyd's logs](docs/how-it-works.md#chronyds-logs)).  In
   `/etc/chrony/conf.d/chronymon.conf` (Debian's `chrony.conf`
   already sets `logdir /var/log/chrony`):

       log tracking measurements statistics refclocks tempcomp

   then `sudo systemctl restart chrony`.

2. With a GPS receiver and PPS, in `/etc/default/chronymond`:
   - uncomment `CHRONYMOND_GPSD=localhost`, usually as it is, to
     record the receiver's fix and satellites
     ([gpsd](docs/how-it-works.md#gpsd));
   - set `CHRONYMOND_PPS` to the PPS device, `/dev/ppsN` or
     `/dev/ptpN`, to journal missed pulses
     ([PPS edges](docs/how-it-works.md#pps-edges)).

   then `sudo systemctl restart chronymond`.

   `/etc/default/chronymond` and `/etc/default/chronymon-web` are
   yours: the package makes each once, from its documented copy in
   `/usr/share/doc/chronymon/`, and an upgrade never asks about or
   replaces them.  New settings appear in those copies.

3. For an NTP Pool server, set `CHRONYMOND_POOL_ADDRESS` to the
   addresses the pool knows it by, comma-separated, to chart each one's
   pool score
   ([Health](docs/how-it-works.md#health)).

The charts are at `http://localhost:8323/`; Prometheus metrics at
`/metrics`, and a health check at `/healthz`
([Prometheus](docs/how-it-works.md#prometheus-and-health-checks)).

## How it works

More in [docs/how-it-works.md](docs/how-it-works.md): settings, the
network, the kiosk, chronyd's logs and events.

- `chronymond` polls chronyd's control socket, or
  [its UDP command port](docs/how-it-works.md#over-udp), every second
  and reads chronyd's logs (`log tracking measurements statistics
  refclocks tempcomp`), history included.  It commits every 30 s, to
  spare an SD card ([why](docs/how-it-works.md#programs)).  It runs
  as `_chrony`: the socket admits only chronyd's user and root.
- `chronymon-web` serves the database read-only on
  `127.0.0.1:8323`, without authentication.  uPlot comes from a CDN.
  Visitors from the internet get a public view, clients' addresses
  masked ([who](docs/how-it-works.md#the-public-view)).
  `/kiosk` is one screen for a display across a room
  ([options](docs/how-it-works.md#kiosk)).

Options: `--help`, or `CHRONYMOND_*` and `CHRONYMON_WEB_*` in the
environment.

## Developing

    cargo run -p chronymon-web --example synthetic -- /tmp/demo.sqlite
    cargo run -p chronymon-web -- --database /tmp/demo.sqlite

    make hooks        # once per clone
    make ci           # fmt, clippy, tests, shellcheck, actionlint
    make test-web     # browser tests
    make screenshots  # docs/images

The browser targets use Node after `make web-deps`, else Docker.  The
synthetic data can end as other kinds of host, `ntp`, `gpsd-stopped`
or `backups` (`synthetic -- DATABASE HOURS HOST`), and the browser
tests read each through the real server: what its strip and kiosk say,
and that nothing in them overflows or overlaps at phone, laptop and
television sizes.

## License

MIT OR Apache-2.0.

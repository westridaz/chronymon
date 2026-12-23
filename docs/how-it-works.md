# How chronymon works

## Programs

The `chronymon` package ([installing](../README.md#installing))
carries both programs and starts both:

| Program | Runs as | Does |
| - | - | - |
| `chronymond` | `_chrony`, group `chronymon` | polls chronyd every second, reads its logs, writes `/var/lib/chronymon/chronymon.sqlite`, committing every 30 s |
| `chronymon-web` | `chronymon` | serves the charts on 127.0.0.1:8323 |

Each reads its settings from `/etc/default/<program>`; every setting
there is commented out and shows its default.

chronymond commits what it writes every 30 s
(`CHRONYMOND_COMMIT_INTERVAL`, rounded up to whole polls), not every
poll: a commit rewrites the same few pages of the database whatever it
holds: on a Raspberry Pi, per-poll commits wrote about 3.5 GB a day,
commits every 30 s a third of that and every 120 s an eighth, which
suits an SD card.  An NVMe drive or an SSD takes even per-poll commits
in its stride, so 0 to 5 s there keeps the strip live.  The cost: the
pages lag by up to an interval (the strip's "polled N s ago" counts up
to it and drops),
and a crash or a kill loses up to an interval of polls, journaled as a
crash at the next start; a power cut, as before, also what the kernel
had not yet written out.  What it read of chronyd's logs is read
again.  The daemon holds the database's write lock nearly always, so
stop it before writing to the database by hand (`VACUUM`, say).
An event commits sooner, at most once every 5 s, so the journal and
the charts' event marks keep up.  `0` commits every poll.

An open page reloads itself when `chronymon-web` restarts, as an
upgrade does, so a display left running picks up the new pages: every
`/api/status` answer names the server's run, and a page that sees
another reloads, once it has been open a minute and the page itself
answers.  A page from a server older than this has no such code, and
is reloaded once by hand.

## Why `_chrony`

chronyd's control socket admits only its own user and root:
chronyd makes `/run/chrony` 0750 and `chronyd.sock` 0755, so being in
the `_chrony` group is not enough to send to it, nor to bind the
client's socket beside it for chronyd's replies.  chronymond sends
only read-only reports.  The web view, which is what faces the
network, runs as its own user and reads the database through group
`chronymon`, read-only, so a fault in it can neither reach chronyd's
socket nor alter the record.

Without access to the socket chronymond does not start, and says
which user it needs.  With access but no chronyd, it runs and records
chronyd as down until chronyd answers.

`ReadWritePaths=-/run/chrony`: the `-` lets the unit start, and record
chronyd as down, when `/run/chrony` does not exist yet (chrony not
started, or stopped: chrony's unit removes it), where without it the
unit fails at namespace setup (`226/NAMESPACE`).  Whether a
`/run/chrony` made later is writable depends on systemd: 259 leaves
`/run` writable under `ProtectSystem=strict`, and chronymond carries
on.  Where it is read-only, chronymond cannot bind its socket there,
records its stop, and exits with an error; systemd restarts it 5 s
later, with `/run/chrony` writable.  Both tested in a systemd
container.

The unit is wanted by chrony's as well as by boot
(`WantedBy=chrony.service`): each start of chrony starts chronymond if
it is not running, such as after its start limit was reached while
chrony was broken.  It is not stopped with chrony, whose stopping it
records.

## Over UDP

chronymond can ask chronyd's UDP command port instead of its socket:
`CHRONYMOND_SOCKET=127.0.0.1` in `/etc/default/chronymond`, or `::1`,
or with a port, `127.0.0.1:323`, `[::1]:323`.  chronyd answers there
only the commands open to the network, through 4.6 never `ntpdata`
or `selectdata`.  From 4.7 `chrony.conf` can open them; the list
replaces the default, so it names every report chronymond reads:

    opencommands sources sourcestats sourcename tracking ntpdata selectdata serverstats

Without it chronymond names that line and exits.  `serverstats` is
optional: without it the Traffic page has no server counters, and the
rest is recorded as before.  chronyd answers
localhost and the hosts `cmdallow` allows; others it ignores, and
chronymond records chronyd as down.  With `cmdratelimit`, a poll,
four requests a source, may be over the limit.

The package's unit runs chronymond as `_chrony` either way, for
chronyd's logs and PID file.

## OLD

Beside the range control, an OLD pill says the charts' last good read
is more than a minute old, its age in its title; a click reads again.
Auto on a long range reads again only every few minutes, a read can
fail, and a tab left open on a server that stopped shows what it last
had.  A range now past is not read again by design, and shows none.

## The public view

A dashboard put on the internet should not list who uses the server.
A visitor not on the LAN gets the public view: the busiest clients'
addresses masked, IPv4 to its /16 and IPv6 to its /32, the LAN's
busiest left out, and no database path in the footer, which says
"public view" instead.  The masking is done by the server, so the API
gives no more than the page shows.  Behind a reverse proxy on the LAN
(nginx, Caddy, cloudflared) the connection is the proxy's, so the
visitor is the client it says it forwards for: `X-Forwarded-For`'s
last entry, the one the nearest proxy wrote, else `X-Real-IP`, else
`Forwarded`'s last `for=`.  That is believed only from a LAN address,
as anyone could send it; one that cannot be read is the internet.  A
proxy that sends none of these makes everyone look local:
`CHRONYMON_WEB_PUBLIC=always` gives everyone the public view, for a
port only the proxy reaches, and `never` turns it off.

## Traffic

The Traffic page shows chronyd as an NTP server: requests received,
responses sent and requests dropped by rate limiting, per second, and
the requests chronyd sent its own NTP sources, per hour.  chronymond
records `serverstats`' counters at most a minute apart while they
change; the page spreads the difference between two rows evenly over
the time between them, and leaves out an interval in which a counter
went back, chronyd having restarted.  Responses sent are the transmit
timestamps chronyd counts, one as each response is made
(`CLG_UpdateNtpStats`, clientlog.c); chrony before 4.4 does not count
them, and the page shows received and dropped alone.

## Clients

Every `CHRONYMOND_CLIENTS_INTERVAL` seconds, 300 by default, chronymond
reads chronyd's client log (`clients`, read-only: its counters are
never reset) and records how many NTP clients it holds, over IPv4 and
IPv6, how many asked within the interval, and the 25 busiest from
the internet and the 25 busiest on the LAN apart: a private (RFC
1918), shared (RFC 6598), link-local, loopback or unique-local
address is the LAN's.  Apart, because the LAN's clients, asking every
few seconds, would otherwise fill the list.  The log
holds as many clients as `clientloglimit` allows, the oldest dropped,
so on a busy server it is the recent clients, not all of them.  The
Traffic page shows them.  Over UDP chronyd refuses `clients`, and
nothing is counted.

## Servers

The Servers page puts this server beside the other NTP servers on the
network that chronymond cannot run on: appliances whose status it
reads over HTTP every minute (`CHRONYMOND_APPLIANCES`, `NAME=URL`).
CenterClick's NTP appliances serve it at `/json`: model and software,
NTP status, stratum, clock and system jitter, PLL frequency, packet
rates, clients tracked, GNSS fix, satellites and mean signal,
temperature (Fahrenheit converted where the appliance shows it) and
uptime, a row a read in `appliance` (schema 15), with the reason when
a read fails.  A card each, and charts of requests, satellites used,
signal and temperature for them all, averaged onto one grid.  An
appliance named as chronyd's source for it (or by the first part of
the source's name) also shows chronyd's offset of it, against this
server's clock: the check none of them can make alone, charted over
the range.

## Watching an appliance

chronymond can watch one `CenterClick` appliance alone, in place of
chronyd (`CHRONYMOND_WATCH=NAME=URL`), for a dashboard of its own:
the database records the appliance's name (`meta`
`watched_appliance`), and chronymon-web then serves the appliance's
Live page at `/` and keeps the nav to the pages it fills.  chronyd,
its logs, PPS and gpsd are not read.

Every 30 s it reads `/json`, and records

- `status`: up while the appliance answers, down, with the reason,
  while not; the strip says UNREACHABLE;
- `appliance`: everything the status gives, schema 16 adding the
  oscillator's discipline, the PPS's frequency, deviation and offsets
  (the appliance's Timing Status: PPS-GPS, PPS-IN, PPS-OUT, PPS-HOLD),
  PTP's port state, the power's status, the board's and oscillator's
  temperatures and the clients by address family;
- `server_stats`: requests received and responses sent, counted from
  the packet rates, each a minute's average, as chronyd's counters
  are: not across a gap of more than 4 reads, after which the
  appliance's requests are not known;
- every minute, `gnss`, `gnss_constellation` and `gnss_satellite`
  from its receiver's fix and `sat_list`, and its place in whole
  degrees unless the appliance hides its location (`HIDELOC`);
- every 15 minutes, with `CHRONYMOND_POOL_ADDRESS`, its pool score for
  each address the pool knows it by, as for chronyd's server;
- every minute, `appliance_source` (schema 17): its NTP sources, from
  its NTP Details page (`/ntp`), its ntpd's peer table as `ntpq -p`
  prints it, a row a source: its mark (system peer, PPS peer,
  candidate, outlier, falseticker), remote, refid, stratum, type, the
  seconds since its last packet, poll, reach, and delay, offset and
  jitter, which the table gives in milliseconds.  The LAN's own
  servers, which the table gives by address, are shown by the names
  `CHRONYMOND_SOURCE_NAMES` gives them (`ADDRESS=NAME`, comma-separated),
  the address on hover; the rest by their address.

Every `CHRONYMOND_WATCH_CLIENTS_INTERVAL` seconds, an hour by
default, it reads the client list, `/clientsjson`: tens of megabytes
on a busy appliance, read as it arrives, never held as text.  Its
clients are counted as chronyd's client log is, the busiest kept and,
with `CHRONYMOND_GEOIP`, placed by country.  At 0 the list is never
read, and the counts come from the status alone.

The Live page shows the appliance's status in its own groups (NTP,
Timing, GPS, System) and charts its jitter, the PPS against the
oscillator, its PLL frequency, the oscillator's discipline, its packet
rates and its satellites, the Timing card and charts only on a model
that reports them (the NTP250 does not).  Sources is its peer table,
and charts of the PPS inputs' offsets, the network servers' offsets
and jitter, and GPSD's offset, each source a color in the table's
order, at most 8 a chart.  GPS is the receiver page as for gpsd, its
signal path drawn from the peer table as chronyd's is from its
sources: ntpd's system peer (`*`) and PPS peer (`o`) serve, its local
clock and its pools are left out, its servers are one box, and its
outputs are its NTP requests, its pool scores (one an address, when it
is in the pool), its PTP port state (on a model that reports one; the
NTP250 does not), its clients, and the reader's browser.  The pages'
titles name the appliance and its model, not chronymon@, as it runs no
chrony.  Health charts the
appliance's temperatures, CPU and memory.

In Docker, `docker/compose.yml` runs one container an appliance from
the published image, `ghcr.io/westridaz/chronymon`: its entrypoint
starts both programs on the volume's database
(`/var/lib/chronymon/chronymon.sqlite`), serving on port 8323, and the
container stops when either does, for its restart policy to start
both again.  It starts as root to give that folder, whether a named
volume or a folder of the host's made it, to uid 10001, and then runs
both programs as that user (`setpriv`).

## GPS

The GPS page shows gpsd's receiver (`CHRONYMOND_GPSD`):

- **The signal path**, at the top, after the NTP1 dashboard's: the
  signals (the GPS sky, saying why where it is not all well, as a weak
  signal; the NTP network, saying where its servers' addresses are:
  the LAN, the internet or both), the receivers (each
  refclock chronyd reads, with its offset over the last hour, and its
  NTP servers in one box, a row each; the selected one marked serving;
  one with no samples says it has none, not an offset of 0), the clock (chronyd, a
  ring ticking with the second)
  and the outputs (requests served, the NTP Pool's score, the active
  clients, and the reader's own browser: its round trip, and how far
  its clock is from the server's, to within half of that).  Each link
  is serving, the path the time takes now; standing by, measured but
  not used; or down.  The time of day serves while the PPS does, as it
  numbers the seconds the pulses mark.  A box clicked shows its
  detail.  A motion switch stops the flow, and is remembered; it is on
  by default, even where the system asks for reduced motion.

- **3D orbital view**: the Earth at night, the receiver on it, and
  each satellite in view where it is in space, the satellites in use
  glowing, each with its last ten minutes as a trail and its orbit
  drawn faint; the Earth turns, and holds still while dragged.  A
  rotate switch stops it, and is remembered in the browser; it is on
  by default, even where the system asks for reduced motion.  The
  orbits, the sky and the cards are read again every 30 seconds,
  whatever the range's refresh, and between the minute's records each
  satellite is carried along its orbit at the rate it last moved.  gpsd gives a satellite's azimuth
  and elevation, not its place; each constellation flies at a known
  height (GPS 26,560 km from the Earth's center, Galileo 29,600,
  GLONASS 25,510, BeiDou's medium orbits 27,906, SBAS, QZSS and
  BeiDou's geosynchronous ones 42,164), so it is where the line from
  the antenna that way meets that sphere.  Its place ten minutes
  earlier gives its orbit's plane and its trail.  The receiver's place is recorded
  only to the nearest whole degree, about 100 km, from TPV's latitude
  and longitude, so a page open to the internet never shows where the
  antenna is; the view is right to about that.  A timing receiver in
  its fixed-position mode may send no latitude and longitude; then
  `CHRONYMOND_RECEIVER_PLACE` (`LATITUDE,LONGITUDE`) gives the place,
  rounded the same way, and without either the view says so.  Heights are drawn
  squeezed.  globe.gl and the night-side Earth come from
  cdn.jsdelivr.net; without them, or WebGL, the view says so.
- **The sky**: every minute, each satellite's azimuth, elevation,
  signal and use, from gpsd's SKY.  The sky view draws where each is now,
  colored by constellation, glowing for the satellites in use, and on
  request its tracks over the range: where they are missing, the
  antenna's view is blocked.  A card per satellite gives its signal.
- **The signal map**, on request: the range's readings by where in
  the sky, in cells of 10 degrees, each shaded by its mean signal, and
  red where at least half the readings heard nothing.  Over a few
  days every part of the sky the constellations cross is filled, so
  what is dim or red is what the antenna does not see well: a wall, a
  roof, a tree.  A cell with fewer than three readings is left out.
- **One satellite**: a card clicked shows its signal and elevation
  over the range, as two charts, with gaps where it was out of sight;
  clicked again, or closed, it goes.

`/gps?kiosk` is the GPS page for a display across a room, as `/kiosk`
is the clock's: the orbits, the sky and the cards alone, without the
nav, the range, the receiver's charts or the colophon, and no scroll.
It reads the views every 30 seconds like the page.
- **The receiver**: its fix (a timing receiver's surveyed-in position
  is a time fix), its satellites used and seen, by constellation
  (gpsd's `gnssid`, or for an NMEA receiver without one, its PRN
  ranges), and their mean signal-to-noise ratio in dB-Hz, a row a
  minute.

With `CHRONYMOND_GEOIP` naming an IP-to-country database in the MMDB
format, each count also places the internet's clients by country
(`client_country`, replaced each time: what is there now, not its
history), shown as a globe shaded by clients, on a log scale as a few
countries have most, and the top fifteen.  DB-IP's free IP to Country
Lite, a few MB, updated monthly, is licensed CC BY 4.0, so the page
credits it; MaxMind's GeoLite2 Country reads the same way.  A city
database works too but is read whole into memory at start, which a
Pi notices.  Clients no database places, and the LAN's, are not
counted by country.  Aggregated, the countries are in the public view.

## Health

The Health page shows the host:

- **The NTP Pool's score**, with `CHRONYMOND_POOL_ADDRESS` set to the
  addresses the pool knows this server by, comma-separated, as a server
  in the pool by its IPv4 and its IPv6 address is: each fetched from
  `www.ntppool.org/scores/ADDRESS/json` every 15 minutes, on a thread
  of its own so a slow site never holds up a poll; and each of the
  pool's monitors, its status, score, round trip and the offset it last
  measured (`?monitor=*`).  Kept by address (schema 18), a line an
  address on the chart and a table of monitors each, those scoring it
  (active, testing) shown and those waiting to (candidates, the
  reserve) folded; the Prometheus metrics label each by `address`.
- **Availability**: the share of the range chronyd was synchronized,
  and at stratum 1, from its tracking rows; a gap of more than five
  minutes between rows, chronymond or chronyd down, is left out rather
  than counted either way.
- **The database**: its size, its free pages, how far back it goes and
  how many days are kept (`CHRONYMOND_RETENTION_DAYS`).  With a number
  of days set, chronymond deletes older measurements hourly, a few
  thousand rows from each table at a time; the journal, the pool's
  scores and the reports are kept.  SQLite reuses the freed pages
  before the file grows, so the file stops growing but does not shrink
  without a `VACUUM`.
- **The host**: its CPU's temperature (thermal zone 0), load, memory
  used, and bytes received and sent on every interface but loopback,
  read from /sys and /proc once a minute.

## Prometheus and health checks

`/metrics` serves the latest of everything recorded in Prometheus's
text format: chronyd's tracking and each source, the server counters,
clients, receivers, the host and the pool score.  A source's selection
state is on `chrony_source_info` alone, so a change of state starts no
new series.  `/healthz` answers 200 while chronymond polls, chronyd is
up and synchronized and not on backups, and 503 otherwise, with each
check in its JSON: for Uptime Kuma and the like.

## Serving the network

Set `CHRONYMON_WEB_LISTEN=0.0.0.0:8323` in `/etc/default/chronymon-web`
and restart it.  The view is read-only and asks for no password.

## Kiosk

`http://<host>:8323/kiosk` is one screen for an unattended landscape
display, headed `chronyd@<host>`; every page is titled
`chronymon@<host>`.  Left, in large type, the sync state, the host's time in UTC
(below it the date, and the display's local time), the reference,
offset, frequency and skew, then the sources; right, a day of charts
and the newest events.  The time is the server's at its last answer,
counted on by the display's own clock; it stops, dimmed and showing
its age, once no answer has come for 3 s, and is dimmed while the feed
is not live.  The sources and events lose their last rows rather than
scroll, the sources with a row saying how many more.  The offset
overlay draws the sources listed, each in its color there, but a
refclock another is locked to (see "Paired refclocks").  Each chart's
y axis fits the bulk of what it draws, its 0.5% to 99.5% and half that
span again either side; a bucket past that, as a source's first
samples after chronyd restarts or a step after a boot, is drawn at the
axis's edge with a marker, and the title counts them ("0 below and 12
above the axis").  Nothing past it, nothing is clipped.  The other
pages always show the whole range.  No nav, controls,
colophon or pointer, and it never scrolls: full size from 1440x1080
CSS pixels, scaled down to fit a smaller screen.  It never changes its
address.  It reloads itself when the server restarts, as every page does
(see "Programs").  A reload paints the last status, sources and
events, kept in the browser's local storage and marked LAST SEEN,
before the first poll answers; without storage it starts empty.

Under the sync state, a line for each thing wrong now that the clock's
figures do not show, red or amber, worst first, and the panel edged in
the worst one's color: a PPS pulse missing, flapping or its device
unreadable, a receiver without a fix, gpsd down ("Now wrong" below),
and chrony.conf not read.  The sync state says ON BACKUPS, in amber,
the panel edged amber too, while chronyd is synchronized to other than
its own refclocks: a refclock is listed, not counting one another is
locked to, and no refclock is selected, that one included: gpsd's PPS
over SHM, selected with a kernel PPS locked to it beside it, is the
host's clock (`/api/status`'s `on_backups`).  A
refclock kept only to be watched, `noselect` and paired to nothing,
reads as one chronyd should be using.  It says COASTING, in amber, the
panel edged amber, and the strip's "last update" turns amber, while
the source chronyd has selected answered none of its last 8 polls
(`/api/status`'s `selected_unreachable`): chronyd keeps such a source
selected, as a PPS locked to an NMEA whose gpsd went away, until it is
stale beside the sources still answering, which can be hours, and
meanwhile the clock runs on its last frequency.  A source missing a
few polls is not coasting, however long since the last update.

The other pages' strip shows all of these, coasting and on backups
too, as pills after LIVE, worst first, on a line of their own above
the readings, which sit on a grid, each column lined up from row to
row, and keep their places as the pills come and go.  The strip is
edged in the worst one's color, red or amber, as the kiosk's panel is.
LIVE turns STALE once the daemon's last poll is older than two of its
poll intervals, and 10 s at least, plus the polls a commit holds back:
39 s at the defaults (`/api/status`'s `stale_after`).

| Parameter | |
| - | - |
| `last` | range in seconds, default 86400 (`from`/`to` as on the other pages) |
| `inset` | overscan margin: `N` percent (of width at the sides, of height top and bottom, at most 25), `Npx` pixels; one value for every edge or `X,Y` for sides, then top and bottom (`3`, `2,4`, `40px`); anything else is ignored |
| `debug` | a foot line: how many times this browser has loaded the page with `debug`, whether this load was a navigation or a reload, its uptime, the Chrome version, the viewport, device pixel ratio and scale, and the last uncaught error |

## Paired refclocks

A refclock that another is locked to, `lock` in `chrony.conf`, is
paired: an NMEA receiver whose time of day numbers a PPS's pulses.

    refclock SHM 0 refid NMEA poll 6 offset 43e-3 delay 10e-3 noselect
    refclock PHC /dev/ptp2:extpps:pin=0 refid PPS poll 2 lock NMEA

Beside the PPS its offsets are noise, so the Sources page says "PPS
locked to it" beside its name and starts with its lines hidden,
`?show=NMEA` or its name in a chart's title showing them, and the
kiosk leaves it out.  An NMEA no refclock is locked to
is a source like any other, `noselect` or not.  chronymond reads the
pairing from `chrony.conf`, its `include` and `confdir` files too
(`CHRONYMOND_CHRONY_CONFIG`), when it starts and whenever chronyd
starts again, as chronyd reads it only then.

It reads them as chronyd does, and where chronyd would refuse to start
-- a file it cannot open, an `include` pattern's directory it cannot
search, includes more than 10 deep -- chronymond keeps what it read
last, pairing included, journals `chrony_config_error`, and the status
strip and the kiosk say "chrony.conf not read" until a read succeeds, journaled
`chrony_config_read`.  The daemon
runs as `_chrony` and chronyd reads its configuration as root, so a
file only root can read is one chronyd starts with and chronymond
cannot read.  `CHRONYMOND_CHRONY_CONFIG=none` reads nothing: no
pairing, and every large correction a large offset.

## PPS edges

chronyd logs a pulse only once it accepts it, after its lock and
offset checks, so a gap in its samples is a pulse missing or refused.
chronymond can watch the pulse where the kernel sees it, before
chronyd, and journal every missed edge: `CHRONYMOND_PPS`, comma
separated, none by default.

- `/dev/ppsN`: read through `/sys/class/pps/ppsN/assert`, the last
  edge's time and sequence, which anyone can read.
- `/dev/ptpN[:channel]`: a network card's clock timestamping the
  pulse on a pin, as chrony's `refclock PHC /dev/ptpN:extpps` uses it,
  channel 0 by default.  chronymond reads the clock's timestamp events
  as a second reader.  From Linux 6.7 each reader has its own queue
  of them, so reading takes none from chronyd; on an older kernel
  chronymond refuses the device.  The daemon must be able to read it.
  From systemd 258, udev makes PTP devices `root:clock`, and where
  group `clock` exists the package adds it to the daemon in a drop-in,
  `/etc/systemd/system/chronymond.service.d/clock-group.conf`.  Where
  chrony's packaging makes them `root:_chrony`, as Debian 13's appear,
  the daemon's `_chrony` reads them.  Elsewhere, `root:root` on Debian
  12 and Ubuntu 24.04 without chrony's rule, the device needs a group
  the daemon is in; `pps_down` says why it could not be read.

A network card's clock with a PPS output may also register a
`/dev/ppsN` for it, named after the clock (`/sys/class/pps/ppsN/name`
says `ptp2`).  That may be the clock's own second rather than the
pulse on its pin, so for such a clock watch `/dev/ptpN`.

A single missed edge is journaled: `pps_lost`, then `pps_back` with
how many edges were missed, once pulses land again, however long the
outage.  A loss within 60 s of the last starts `pps_flapping`, and
nothing more is journaled until pulses have run unbroken for 60 s:
`pps_steady`, with the edges missed and the losses in between.

The Refclocks page and the kiosk shade these spans behind their charts: a pulse
missing or a device unreadable in red, flapping in amber, shaded whole,
as no edge within it is journaled.  A single missed edge is a thin
line.

## gpsd

`CHRONYMOND_GPSD=localhost` (or `host:port`) records what gpsd says of
each receiver: whether it has a fix, and its satellites used and seen
and its dilutions of precision, from gpsd's generic TPV and SKY
reports, whatever the receiver.  A row is written when the fix's mode
or status changes, and for satellites and dilutions, compared to 0.1,
at most once a minute: a satellite at the edge of being used flips the
count every few seconds.  gpsd must run with `-n`, as it
does for chronyd, so connecting starts nothing.

A fix is a 3D one, or a timing receiver's surveyed-in position, gpsd's
status 7, whatever its mode.  `fix_lost` and `fix_regained` are
journaled once two reports agree, so a fix wavering once is not two
events; a receiver gpsd says nothing of for 10 s has none.  gpsd
unreachable, or going away, is `gpsd_down`, and `gpsd_up` once it
answers again.

The Refclocks page charts each receiver's satellites used and seen,
PDOP and TDOP, and shades the spans without a fix and with gpsd down.

## Now wrong

What the PPS and gpsd watchers find wrong now, the spans they have
journaled open and not yet closed, the daemon keeps in `meta`
(`troubles`), written when it changes, so a page reads it with the
status rather than from events that may be older than its range.  The
strip and the kiosk show it while the feed is live, and the charts of
Refclocks and the kiosk, over a range reaching now, shade a span open
with no event in the range across all of it, as begun before.

## Steps

`step` and `large_offset` are `makestep`'s rule, from chronyd's
configuration: what chronyd would do with an update's offset.  The
daemon also watches the clock itself: each poll it reads the realtime
clock and boot time, which runs on through a suspend, and a jump of
the one against the other by more than 10% of the time between polls
(the most Linux lets chronyd slew), plus 50 ms, is a step.  Smaller
steps cannot be told from a slew.  A step on the clock with no `step`
by the rule within three polls is `clock_step`; one by the rule the
clock did not take is `step_unseen`, unless it was too small to see.  A second back at midnight UTC is
said to be a leap second.

## chronyd's logs

chronyd's logs give chronymon what its control socket cannot: every
sample (the socket gives the last), refclock and temperature
compensation samples, and the history from before chronymond ran.
chronyd writes them only when told to, in `chrony.conf`:

    logdir /var/log/chrony
    log tracking measurements statistics refclocks tempcomp

chronymond reads every file there at start, rotated and compressed
ones too, then every 10 s.  One it cannot read, a damaged `.gz` say,
is named once in its journal and tried again each time; the others,
and the polling, go on.

## Temperature compensation

The Temperature page sets the clock's own frequency against the
temperature chronyd's `tempcomp` reads, from `tempcomp.log`, which
chronyd writes with a `tempcomp` line and `log tempcomp`.  chronyd
reports the frequency with tempcomp's compensation undone, so the page
takes the logged compensation back out, exactly as chronyd put it in
(`LCL_ReadAbsoluteFrequency`, `local.c`): the clock's own, whatever
the coefficients, 0 or a points file.  The server fits
(`/api/tempcomp/fit`), and the page draws what it gives; the readings
and updates themselves, the compensation taken out, are
`/api/tempcomp`, for a tool of one's own, each update with whether a
PPS steered it: its reference a refclock, not an NTP server, whose
latest raw sample, no more than 10 min before, was a pulse.  The fits
are of the readings themselves, not the charts' buckets: a bucket's
mean temperature is not a reading, and a temperature and a frequency
in one bucket can be most of it apart.  Each of chronyd's clock updates is set against the reading in force
at it, the last before it; one with no reading within three of the
sensor's intervals is left out.  The compensation taken out is the one
in force when the update was made: chronyd's frequency changes only
at an update, whatever compensation follows (`LCL_SetTempComp` keeps
`LCL_ReadAbsoluteFrequency`'s value, `local.c`).  tracking.log's line
is written as the update is made, to the second, and every update has
one, so the log's are the updates wherever chronyd logs tracking.  The
daemon's rows fill in only where the log has none, as where chronyd
does not log tracking: each the latest update at a poll, made after
the poll before, where the daemon was polling then (`poll_interval`),
else after its reference time, fuzzed up to a second earlier.  An
update the compensation may have changed in the time it was made in
is left out, which came first not known; tempcomp.log's times are to
the second.  Neither chronyd's local reference nor its losing its
reference is an update.  The fit is of every update in the range;
`/api/tempcomp` gives a long range every so many, up to 100,000
temperatures and 20,000 updates, each update's compensation found
from all the readings, and the fit's pairs for the scatter as many as
its updates, all read in one snapshot.  The fits, linear and quadratic, are robust (Huber)
least squares: a reading far off the line, an NTP source's wander or
step, pulls it less than it would plain least squares.  The caption
gives each one's R and R^2, and the line's slope.  A long range on a
slow host takes seconds to fit; the page says it is fitting meanwhile,
and waits as long for it as for the history.  On a change of range the
old scatter and caption dim at once, and stay dimmed until the new
range's fit replaces them.

No lag is fitted.  chronyd compensates each reading as it comes, so
the line to paste is the one fitted against the readings as they are.
A sensor that swings with load, a CPU's, leads the crystal, which
warms more slowly: the scatter shows it as a loop, warming and cooling
apart.

Once a range holds a good spread of temperatures, the page's Fit
tempcomp opens a dialog of that range's fit, with Copy, and a block
to put in place of the `tempcomp` line: a comment of the sensor,
the range, the points fitted and the temperatures they span, outside
which the lines are a guess, then a linear and a quadratic line, each
after a comment of how much of the frequency's spread it leaves and
its R and R^2.  Keep one of the two lines; chronyd takes the last.
In each, T0 is the mean temperature, k0 0, and k1 and k2 fitted, in
the sensor's own units (millidegrees, for a Linux sensor).  A fit of
degree d is made only where the temperatures fill at least d + 2 of
five equal stretches of their range, each by 2% of the points: two
temperatures fit a line exactly and three a curve, which say nothing.
The caption says which was not fitted, and why.  A line whose
compensation, as rounded, passes chronyd's 10 ppm at either end of
the temperatures or at the curve's turn between them says so: chronyd
ignores a reading past it.  Updates within an hour of chronyd
starting, as chronymond saw it, are fitted, its estimate still
settling, and the caption and dialog say how many.  A start is a new
PID or the host booting; chronyd answering again after missed polls
is the same process, and counts as a start only where its PID file
is not read.  The sensor and
interval are the ones chronymond read from chronyd's configuration;
without a `tempcomp` line read there, as with `--chrony-config none`,
there is no fit, and a line an earlier run read is forgotten.  A
change of the `tempcomp` line, read when chronyd starts, is journaled
(`tempcomp_changed`, the old line and the new), and a change of its
sensor starts the fit's readings again: those before are another
sensor's.  So does the first line recorded: readings before it, from
tempcomp.log, may be another sensor's; a database from before schema
9 starts them at the daemon's first start.  The caption says when the
readings start, and where a range is all before it, why nothing is
fitted.  A failed or empty read of a range leaves no fit of the one
before to open; one open stays, its text its own range's.  On Ubuntu,
AppArmor lets chronyd read a sensor only by a `hwmon*/temp*_input`
path.

## Events

The journal records, besides chronyd's own changes (reference and leap
changes, sources added and removed):

| Event | Means |
| - | - |
| `step` | an update's offset past chronyd's `makestep` threshold, within its update limit: stepped |
| `large_offset` | the same past the limit, or with no `makestep`: slewed (threshold 1 s without one) |
| `clock_step` | the clock jumped between polls, against boot time, by more than any slew could, with no `step` by `makestep`'s rule within three polls: `chronyc makestep`, chronyd's `-R`, a leap second, or something else setting the clock |
| `step_unseen` | `makestep`'s rule said `step` big enough to see, and the clock did not jump within three polls |
| `chronyd_down`, `chronyd_up` | chronyd stopped or started answering |
| `chronyd_restart` | chronyd's PID changed |
| `chronyd_crash` | chronyd's PID file names a process that is gone |
| `boot` | the host booted |
| `shutdown` | the host was shut down or powered off |
| `host_crash` | the last boot ended without a shutdown: power loss, hard reset, or a kernel crash (said so when pstore holds a record) |
| `daemon_start`, `daemon_stop`, `daemon_crash` | chronymond's own |
| `unsupported` | a reply or log layout this version cannot read |
| `tempcomp_changed` | chronyd's `tempcomp` line changed, as read when it started: the old line and the new |
| `chrony_config_error`, `chrony_config_read` | chronyd's configuration could not be read as chronyd reads it, what was read last kept; read again after that |
| `pps_lost`, `pps_back` | a PPS device missed an edge; its pulses landing again, and how many edges were missed |
| `pps_flapping`, `pps_steady` | a loss within 60 s of the last; pulses unbroken for 60 s after, the edges missed and the losses |
| `pps_down`, `pps_up` | a PPS device could not be read; could again |
| `gpsd_down`, `gpsd_up` | gpsd could not be reached or went away; answered again |
| `fix_lost`, `fix_regained` | a receiver gpsd reports had no fix, two reports in a row or none for 10 s; had one again |

A reference change says from what to what: an NTP source by address,
shown by its name where the sources have one, a refclock by its
reference ID (`GPS`), `local`, or `none` while unsynchronized.  The kiosk's list shows each
event's source and detail after it, as the Journal does.

Between a leap change to unsynchronized and one from it, the clock's
charts on Live and the kiosk break their lines and shade the span:
not under 2 s, as chronyd reports a leap second as unsynchronized.
So do they while chronyd serves its local reference (`local` in
`chrony.conf`), named so; a reference change to it says `local`.

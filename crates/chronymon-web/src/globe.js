// The GPS page's orbital view: the Earth at night, the receiver on it,
// and each satellite it sees where it is in its orbit, with the orbit
// drawn faint and its last ten minutes as a trail.
//
// gpsd gives each satellite's azimuth and elevation from the antenna,
// not its place in space; but each constellation flies at a known
// height, so the satellite is where the line from the antenna in that
// direction meets the sphere of its orbit.  Its place ten minutes
// earlier, found the same way, gives the plane of its orbit.  The
// receiver's place is only known to the nearest whole degree, so all
// of this is right to about that.
//
// Heights are drawn squeezed, so the Earth fills the view and the
// geostationary belt still fits: places are true in direction from the
// Earth's center, not in distance.
//
// globe.gl (three.js within) and the Earth's picture come from the
// CDN; without them, or WebGL, the view says so and the page works on.

"use strict";

const GLOBE_GL_URL = "https://cdn.jsdelivr.net/npm/globe.gl@2.46.2/dist/globe.gl.min.js";
const EARTH_URL = "https://cdn.jsdelivr.net/npm/three-globe@2.45.7/example/img/earth-night.jpg";
// Natural Earth's countries at 1:110m, from the three-globe examples.
const COUNTRIES_URL =
  "https://cdn.jsdelivr.net/npm/three-globe@2.45.7/example/country-polygons/ne_110m_admin_0_countries.geojson";
// Countries Natural Earth gives no ISO_A2 (-99), by name.
const ISO_BY_NAME = { France: "FR", Norway: "NO", "N. Cyprus": "CY", Somaliland: "SO" };

const EARTH_KM = 6371;
// Orbit radii from the Earth's center, km.
const ORBIT_KM = {
  GPS: 26560,
  Galileo: 29600,
  GLONASS: 25510,
  BeiDou: 27906,
  SBAS: 42164,
  QZSS: 42164,
  NavIC: 42164,
};
const GEO_KM = 42164;
// BeiDou's satellites that are not in medium orbits: geostationary
// (C01-C05, C59-C62) and inclined geosynchronous.
const BEIDOU_HIGH = new Set([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 13, 16, 31, 38, 39, 40, 56, 59, 60, 61, 62]);

const orbitKm = (s) =>
  s.constellation === "BeiDou" && BEIDOU_HIGH.has(s.svid) ? GEO_KM : (ORBIT_KM[s.constellation] ?? ORBIT_KM.GPS);

// A height above the ground as drawn, in Earth radii: GPS at about 0.5,
// geostationary at about 0.85.
const drawnAltitude = (km) => 0.15 * (km / EARTH_KM - 1);

// How far the camera sits, in Earth radii above the ground: for the
// orbits, room for the geostationary belt; for the countries, closer.
const VIEW_ALTITUDE = 2.4;
const COUNTRIES_ALTITUDE = 1.7;
// How fast the Earth turns under the camera, in OrbitControls' units:
// a turn in about 70 seconds.
const TURN = 0.9;
// How often the satellites are moved along their orbits, ms.
const MOVE_EVERY = 1000;
// The longest a satellite is carried past its last recorded place, s:
// past it, the data has stopped coming, and it stays put.
const MOST_AHEAD = 180;
// The time between a satellite's place and its earlier one, s.
const EARLIER = 600;

const RAD = Math.PI / 180;
// The most a satellite's orbit is believed to carry it in ten minutes,
// degrees.
const MOST_SWEPT = 15;

// Earth-centered, Earth-fixed unit vectors at a latitude and longitude:
// the place, and east, north and up there.
function frame(lat, lon) {
  const [sf, cf, sl, cl] = [Math.sin(lat * RAD), Math.cos(lat * RAD), Math.sin(lon * RAD), Math.cos(lon * RAD)];
  return { up: [cf * cl, cf * sl, sf], east: [-sl, cl, 0], north: [-sf * cl, -sf * sl, cf] };
}

const add = (a, b, k = 1) => a.map((v, i) => v + k * b[i]);
const dot = (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
const cross = (a, b) => [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
const norm = (a) => Math.hypot(...a);
const unit = (a) => a.map((v) => v / norm(a));

// Where a satellite seen at an azimuth and elevation from `f`'s place
// is, in km from the Earth's center: on the line that way, at `km`.
function place(f, azimuth, elevation, km) {
  const [ca, sa, ce, se] = [Math.cos(azimuth * RAD), Math.sin(azimuth * RAD), Math.cos(elevation * RAD), Math.sin(elevation * RAD)];
  const d = add(add(f.east.map((v) => v * ce * sa), f.north, ce * ca), f.up, se);
  const r0 = f.up.map((v) => v * EARTH_KM);
  const b = dot(r0, d);
  const t = -b + Math.sqrt(b * b - (EARTH_KM * EARTH_KM - km * km));
  return add(r0, d, t);
}

// An Earth-fixed direction as globe.gl's latitude, longitude and
// altitude, at the drawn height of an orbit `km` from the center.
function latLngAlt(p, km) {
  const [x, y, z] = unit(p);
  return { lat: Math.asin(z) / RAD, lng: Math.atan2(y, x) / RAD, alt: drawnAltitude(km) };
}

// Points around the circle through `u` with normal `n`, from 0 to `to`
// degrees, as globe.gl path points.
function arc(u, n, km, to, step = 2) {
  const v = cross(n, u);
  const points = [];
  for (let a = 0; a <= to + 1e-9; a += step) {
    const { lat, lng, alt } = latLngAlt(add(u.map((x) => x * Math.cos(a * RAD)), v, Math.sin(a * RAD)), km);
    points.push([lat, lng, alt]);
  }
  return points;
}

let loading = null;
function loadGlobeGl() {
  if (window.Globe) return Promise.resolve(window.Globe);
  loading ??= new Promise((resolve, reject) => {
    const script = document.createElement("script");
    script.src = GLOBE_GL_URL;
    script.crossOrigin = "anonymous";
    script.onload = () => (window.Globe ? resolve(window.Globe) : reject(new Error("no Globe")));
    script.onerror = () => {
      loading = null;
      reject(new Error("globe.gl did not load"));
    };
    document.head.append(script);
  });
  return loading;
}

function haveWebgl() {
  try {
    return !!document.createElement("canvas").getContext("webgl2");
  } catch {
    return false;
  }
}

// A satellite, or the receiver, as a glowing dot.
function marker(d) {
  const el = document.createElement("div");
  el.className = `orbit-dot${d.used ? " used" : ""}${d.receiver ? " receiver" : ""}`;
  el.style.setProperty("--c", d.color);
  el.title = d.title;
  return el;
}

// One globe per host, kept across reloads of the data: the camera stays
// where the reader turned it.
const globes = new WeakMap();
// The globes being made, so two draws at once make one.
const making = new WeakMap();

// A globe in `host`, made once: transparent, the night Earth, turning
// unless `turning` is false, holding still while dragged.  Null, with
// the reason said in `host`, without WebGL or globe.gl.
function makeGlobe(host, turning, setup) {
  if (!making.has(host)) {
    making.set(host, madeGlobe(host, turning, setup).then((globe) => {
      if (globe) globes.set(host, globe);
      return globe;
    }));
  }
  return making.get(host);
}

async function madeGlobe(host, turning, setup) {
  if (!haveWebgl()) {
    host.innerHTML = `<p class="muted">this view needs WebGL, which this browser has off</p>`;
    return null;
  }
  let Globe;
  try {
    Globe = await loadGlobeGl();
  } catch {
    host.innerHTML = `<p class="muted">this view needs globe.gl from cdn.jsdelivr.net, which did not load</p>`;
    return null;
  }
  host.innerHTML = "";
  const size = () => [host.clientWidth || 400, host.clientHeight || 360];
  const [w, h] = size();
  const globe = new Globe(host, { animateIn: false })
    .width(w)
    .height(h)
    .backgroundColor("rgba(0,0,0,0)")
    .globeImageUrl(EARTH_URL)
    .showAtmosphere(true)
    .atmosphereColor("#3a8fd6")
    .atmosphereAltitude(0.16);
  setup(globe);
  const controls = globe.controls();
  controls.autoRotate = turning;
  controls.autoRotateSpeed = TURN;
  controls.enablePan = false;
  globe.turning = turning;
  // Hold still while the reader drags it, and turn again after.
  controls.addEventListener("start", () => (controls.autoRotate = false));
  controls.addEventListener("end", () => (controls.autoRotate = globe.turning));
  new ResizeObserver(() => {
    const [w, h] = size();
    globe.width(w).height(h);
  }).observe(host);
  // Drawn only while on screen.
  new IntersectionObserver(([e]) => (e.isIntersecting ? globe.resumeAnimation() : globe.pauseAnimation())).observe(host);
  return globe;
}

// The countries' polygons, fetched once.
let countryShapes = null;
const loadCountries = () =>
  (countryShapes ??= fetch(COUNTRIES_URL)
    .then((r) => (r.ok ? r.json() : Promise.reject(new Error(`countries: ${r.status}`))))
    .then((g) =>
      g.features.map((f) => {
        const p = f.properties;
        p.iso = p.ISO_A2 && p.ISO_A2 !== "-99" ? p.ISO_A2 : (ISO_BY_NAME[p.NAME] ?? null);
        return f;
      }),
    )
    .catch((e) => {
      countryShapes = null;
      throw e;
    }));

// Draw `counts`, clients by ISO 3166-1 alpha-2 code, as countries shaded
// on a globe in `host`: brighter with more clients, on a log scale, as
// a few countries have most.  `name` names a country by its code.
export async function drawCountries(host, counts, name, turning = true) {
  let globe = globes.get(host);
  if (!globe) {
    globe = await makeGlobe(host, turning, (g) =>
      g
        .polygonAltitude(0.006)
        .polygonSideColor(() => "rgba(56, 189, 248, 0.15)")
        .polygonStrokeColor(() => "rgba(160, 190, 220, 0.25)")
        .polygonsTransitionDuration(0),
    );
    if (!globe) return;
    if (!globe.aimed) globe.pointOfView({ lat: 35, lng: 10, altitude: COUNTRIES_ALTITUDE }, 0);
    globe.aimed = true;
  }
  let shapes;
  try {
    shapes = await loadCountries();
  } catch {
    return;
  }
  const most = Math.max(1, ...Object.values(counts));
  const share = (n) => (n ? Math.log1p(n) / Math.log1p(most) : 0);
  globe
    .polygonCapColor((f) => {
      const t = share(counts[f.properties.iso] ?? 0);
      return t ? `rgba(56, 189, 248, ${(0.18 + 0.72 * t).toFixed(2)})` : "rgba(20, 30, 45, 0.35)";
    })
    .polygonLabel((f) => {
      const iso = f.properties.iso;
      const n = counts[iso] ?? 0;
      return `<div class="globe-tip">${name(iso, f.properties.NAME)}: ${n.toLocaleString()} client${n === 1 ? "" : "s"}</div>`;
    })
    .polygonsData(shapes);
}


// Draw `receiver`'s satellites around the Earth in `host`, the receiver
// at `where`, [latitude, longitude] in whole degrees.  `colors` and
// `letters` are by constellation.
export async function drawGlobe(host, receiver, where, colors, letters, turning = true) {
  let globe = globes.get(host);
  if (!globe) {
    globe = await makeGlobe(host, turning, (g) =>
      g
        .showGraticules(true)
        .htmlElement(marker)
        .htmlAltitude("alt")
        .htmlTransitionDuration(0)
        .pathPoints("points")
        .pathPointLat((p) => p[0])
        .pathPointLng((p) => p[1])
        .pathPointAlt((p) => p[2])
        .pathColor("color")
        .pathStroke("stroke")
        .pathTransitionDuration(0),
    );
    if (!globe) return;
    if (!globe.moving) {
      globe.aimed = null;
      globe.moving = [];
      setInterval(() => move(globe), MOVE_EVERY);
    }
  }
  fill(globe, receiver, where, colors, letters);
}

// Turn the globe in `host`, or stop it.
export function rotateGlobe(host, turning) {
  const globe = globes.get(host);
  if (!globe) return;
  globe.turning = turning;
  globe.controls().autoRotate = turning;
}

// Carry each satellite along its orbit from where it was last
// recorded, at the rate it moved over the ten minutes before.
function move(globe) {
  if (!globe.moving.length || document.hidden) return;
  for (const m of globe.moving) {
    const ahead = Math.min(MOST_AHEAD, Math.max(0, Date.now() / 1000 - m.at));
    const a = m.rate * ahead * RAD;
    Object.assign(m.mark, latLngAlt(add(m.u.map((x) => x * Math.cos(a)), m.v, Math.sin(a)), m.km));
  }
  globe.htmlElementsData(globe.htmlElementsData());
}

function fill(globe, receiver, [lat, lon], colors, letters) {
  const f = frame(lat, lon);
  const dots = [{ lat, lng: lon, alt: 0.005, color: "#f87171", receiver: true, title: "the receiver, to the nearest degree" }];
  const paths = [];
  const moving = [];
  // The orbits drawn, so satellites that share one draw it once.
  const rings = [];
  for (const s of receiver.satellites) {
    if (s.azimuth == null || s.elevation == null) continue;
    const km = orbitKm(s);
    const color = colors[s.constellation] ?? "#8b929c";
    const now = place(f, s.azimuth, s.elevation, km);
    const name = `${letters[s.constellation] ?? "?"}${s.svid}`;
    const mark = {
      ...latLngAlt(now, km),
      color,
      used: s.used,
      title: `${name}, ${s.constellation}: ${s.snr == null ? "no signal" : `${s.snr} dB-Hz`}, ${s.used ? "used" : "not used"}`,
    };
    dots.push(mark);
    // The orbit: the plane through the Earth's center, here, and where
    // it was; none for one that has barely moved, which is
    // geostationary or not seen long enough.
    if (!s.earlier) continue;
    const before = place(f, s.earlier[0], s.earlier[1], km);
    const normal = cross(before, now);
    const swept = Math.asin(Math.min(1, norm(normal) / (km * km))) / RAD;
    // A medium orbit moves 2-4 degrees in ten minutes; much more is a
    // misread, and draws no orbit.
    if (swept < 0.5 || swept > MOST_SWEPT) continue;
    const n = unit(normal);
    moving.push({ mark, km, at: receiver.at, rate: swept / EARLIER, u: unit(now), v: cross(n, unit(now)) });
    // Its last ten minutes, a trail fading out behind it.
    paths.push({ points: arc(unit(before), n, km, swept, 0.25), color: [`${color}00`, color], stroke: s.used ? 1.6 : 0.9 });
    if (rings.some((r) => r.km === km && Math.abs(dot(r.n, n)) > Math.cos(4 * RAD))) continue;
    rings.push({ km, n });
    paths.push({ points: arc(unit(now), n, km, 360), color: "rgba(160, 190, 220, 0.14)", stroke: null });
  }
  if (receiver.satellites.some((s) => orbitKm(s) === GEO_KM)) {
    paths.push({ points: arc([1, 0, 0], [0, 0, 1], GEO_KM, 360), color: "rgba(160, 190, 220, 0.10)", stroke: null });
  }
  globe.moving = moving;
  globe.htmlElementsData(dots).pathsData(paths);
  move(globe);
  // Look down on the receiver, once; after, where the reader left it.
  const aim = `${lat},${lon}`;
  if (globe.aimed !== aim) {
    globe.aimed = aim;
    globe.pointOfView({ lat, lng: lon, altitude: VIEW_ALTITUDE }, 0);
  }
}

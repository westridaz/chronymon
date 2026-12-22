// The GPS page's orbital view: the Earth, the receiver on it, and each
// satellite it sees where it is in its orbit, with the orbit drawn.
//
// gpsd gives each satellite's azimuth and elevation from the antenna,
// not its place in space; but each constellation flies at a known
// height, so the satellite is where the line from the antenna in that
// direction meets the sphere of its orbit.  Its place ten minutes
// earlier, found the same way, gives the plane of its orbit, which is
// drawn as a ring.  The receiver's place is only known to the nearest
// whole degree, so all of this is right to about that.
//
// Heights are drawn squeezed, so the Earth and the geostationary ring
// both fit: distances from the Earth's center are true in direction,
// not in scale.
//
// three.js comes from the CDN; without it, or without WebGL, the view
// says so and the rest of the page works on.

"use strict";

// three.js and its controls, by the names the page's import map gives
// them; the controls import "three" by that name too.
const THREE_URL = "three";
const CONTROLS_URL = "three/addons/controls/OrbitControls.js";
// The Earth at night, from the three.js examples.
const EARTH_URL = "https://cdn.jsdelivr.net/gh/mrdoob/three.js@r160/examples/textures/planets/earth_lights_2048.png";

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
  IMES: EARTH_KM,
};
const GEO_KM = 42164;
// BeiDou's satellites that are not in medium orbits: geostationary
// (C01-C05, C59-C62) and inclined geosynchronous.
const BEIDOU_HIGH = new Set([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 13, 16, 31, 38, 39, 40, 56, 59, 60, 61, 62]);

const orbitKm = (s) =>
  s.constellation === "BeiDou" && BEIDOU_HIGH.has(s.svid) ? GEO_KM : (ORBIT_KM[s.constellation] ?? ORBIT_KM.GPS);

// A radius in km as drawn, in Earth radii: the Earth true, the space
// above it shrunk, so GPS sits at about 1.9 and geostationary at 2.7.
const drawn = (km) => 1 + 0.3 * (km / EARTH_KM - 1);

const RAD = Math.PI / 180;

// Earth-centered, Earth-fixed unit vectors at a latitude and longitude:
// the place, and east, north and up there.
function frame(lat, lon) {
  const [sf, cf, sl, cl] = [Math.sin(lat * RAD), Math.cos(lat * RAD), Math.sin(lon * RAD), Math.cos(lon * RAD)];
  return {
    up: [cf * cl, cf * sl, sf],
    east: [-sl, cl, 0],
    north: [-sf * cl, -sf * sl, cf],
  };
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

// Earth-fixed to three.js's frame: y up the pole, longitude 0 where a
// sphere's texture has it.
const toThree = (THREE, [x, y, z], scale = 1) => new THREE.Vector3(x * scale, z * scale, -y * scale);

let three = null;
async function loadThree() {
  if (!three) {
    three = Promise.all([import(THREE_URL), import(CONTROLS_URL)]).catch((e) => {
      three = null;
      throw e;
    });
  }
  return three;
}

// A text label as a sprite, in the page's monospace.
function label(THREE, text, color) {
  const canvas = document.createElement("canvas");
  const scale = 2;
  canvas.width = 64 * scale;
  canvas.height = 24 * scale;
  const g = canvas.getContext("2d");
  g.scale(scale, scale);
  g.font = "600 15px ui-monospace, Menlo, monospace";
  g.textAlign = "center";
  g.textBaseline = "middle";
  g.fillStyle = color;
  g.fillText(text, 32, 12);
  const sprite = new THREE.Sprite(
    new THREE.SpriteMaterial({ map: new THREE.CanvasTexture(canvas), depthWrite: false, transparent: true }),
  );
  sprite.scale.set(0.5, 0.19, 1);
  return sprite;
}

// One globe per host, kept across reloads of the data: the camera stays
// where the reader turned it.
const globes = new WeakMap();

// Draw `receiver`'s satellites around the Earth in `host`, the receiver
// at `where` ([latitude, longitude], whole degrees, or null).  `colors`
// and `letters` are by constellation.
export async function drawGlobe(host, receiver, where, colors, letters) {
  let globe = globes.get(host);
  if (!globe) {
    let THREE, OrbitControls;
    try {
      const [core, controls] = await loadThree();
      THREE = core;
      OrbitControls = controls.OrbitControls;
    } catch {
      host.innerHTML = `<p class="muted">the orbital view needs three.js from cdn.jsdelivr.net, which did not load</p>`;
      return;
    }
    const canvas = document.createElement("canvas");
    let renderer;
    try {
      renderer = new THREE.WebGLRenderer({ canvas, antialias: true, alpha: true });
    } catch {
      host.innerHTML = `<p class="muted">the orbital view needs WebGL, which this browser has off</p>`;
      return;
    }
    host.innerHTML = "";
    host.append(canvas);
    renderer.setPixelRatio(Math.min(2, devicePixelRatio));
    const scene = new THREE.Scene();
    const camera = new THREE.PerspectiveCamera(40, 1, 0.1, 100);
    const controls = new OrbitControls(camera, canvas);
    controls.enableDamping = true;
    controls.enablePan = false;
    controls.minDistance = 2;
    controls.maxDistance = 14;
    controls.autoRotate = !matchMedia("(prefers-reduced-motion: reduce)").matches;
    controls.autoRotateSpeed = 0.35;

    const earth = new THREE.Mesh(
      new THREE.SphereGeometry(1, 96, 64),
      new THREE.MeshBasicMaterial({ color: 0x1b2a44 }),
    );
    scene.add(earth);
    new THREE.TextureLoader().load(EARTH_URL, (texture) => {
      texture.colorSpace = THREE.SRGBColorSpace;
      earth.material = new THREE.MeshBasicMaterial({ map: texture, color: 0xffffff });
      // The lights alone leave the oceans black: a faint blue under them.
      const under = new THREE.Mesh(
        new THREE.SphereGeometry(0.998, 96, 64),
        new THREE.MeshBasicMaterial({ color: 0x0d1a30 }),
      );
      scene.add(under);
      earth.material.transparent = true;
      earth.material.blending = THREE.AdditiveBlending;
    });
    // Graticule: every 30 degrees.
    const grid = new THREE.Group();
    const gridMaterial = new THREE.LineBasicMaterial({ color: 0x3a5a8a, transparent: true, opacity: 0.25 });
    for (let lat = -60; lat <= 60; lat += 30) {
      const points = [];
      for (let lon = 0; lon <= 360; lon += 5) points.push(toThree(THREE, frame(lat, lon).up, 1.002));
      grid.add(new THREE.Line(new THREE.BufferGeometry().setFromPoints(points), gridMaterial));
    }
    for (let lon = 0; lon < 360; lon += 30) {
      const points = [];
      for (let lat = -90; lat <= 90; lat += 5) points.push(toThree(THREE, frame(lat, lon).up, 1.002));
      grid.add(new THREE.Line(new THREE.BufferGeometry().setFromPoints(points), gridMaterial));
    }
    scene.add(grid);
    // A thin glow at the limb.
    scene.add(new THREE.Mesh(
      new THREE.SphereGeometry(1.04, 64, 48),
      new THREE.MeshBasicMaterial({ color: 0x38bdf8, transparent: true, opacity: 0.07, side: THREE.BackSide }),
    ));

    const layer = new THREE.Group();
    scene.add(layer);
    globe = { THREE, renderer, scene, camera, controls, layer, aimed: null, visible: true };
    globes.set(host, globe);

    const resize = () => {
      const w = host.clientWidth || 400;
      const h = Math.min(520, Math.max(320, w * 0.75));
      renderer.setSize(w, h, false);
      canvas.style.width = "100%";
      canvas.style.height = `${h}px`;
      camera.aspect = w / h;
      camera.updateProjectionMatrix();
    };
    resize();
    new ResizeObserver(resize).observe(host);
    new IntersectionObserver(([e]) => (globe.visible = e.isIntersecting)).observe(host);
    // Stop turning while the reader drags; resume after.
    controls.addEventListener("start", () => (controls.autoRotate = false));
    const tick = () => {
      requestAnimationFrame(tick);
      if (!globe.visible || document.hidden) return;
      controls.update();
      renderer.render(scene, camera);
    };
    tick();
  }
  fill(globe, receiver, where, colors, letters);
}

function fill(globe, receiver, where, colors, letters) {
  const { THREE, layer, camera, controls } = globe;
  for (const child of [...layer.children]) {
    layer.remove(child);
    child.traverse?.((o) => {
      o.geometry?.dispose();
      o.material?.map?.dispose();
      o.material?.dispose();
    });
  }
  const [lat, lon] = where ?? [0, 0];
  const f = frame(lat, lon);
  const home = toThree(THREE, f.up, 1.0);

  // The receiver.
  const pin = new THREE.Mesh(new THREE.SphereGeometry(0.035, 16, 12), new THREE.MeshBasicMaterial({ color: 0xffffff }));
  pin.position.copy(home);
  layer.add(pin);
  const halo = new THREE.Mesh(
    new THREE.RingGeometry(0.05, 0.065, 32),
    new THREE.MeshBasicMaterial({ color: 0xffffff, transparent: true, opacity: 0.6, side: THREE.DoubleSide }),
  );
  halo.position.copy(home).multiplyScalar(1.001);
  halo.lookAt(home.clone().multiplyScalar(2));
  layer.add(halo);

  // The orbits drawn, so satellites that share one draw it once.
  const rings = [];
  for (const s of receiver.satellites) {
    if (s.azimuth == null || s.elevation == null) continue;
    const km = orbitKm(s);
    const now = place(f, s.azimuth, s.elevation, km);
    const color = new THREE.Color(colors[s.constellation] ?? "#8b929c");
    const at = toThree(THREE, now, drawn(km) / km);

    const sat = new THREE.Mesh(
      new THREE.SphereGeometry(s.used ? 0.05 : 0.035, 16, 12),
      new THREE.MeshBasicMaterial({ color, transparent: !s.used, opacity: s.used ? 1 : 0.45 }),
    );
    sat.position.copy(at);
    layer.add(sat);
    const tag = label(THREE, `${letters[s.constellation] ?? "?"}${s.svid}`, s.used ? "#e6e8eb" : "#8b929c");
    tag.position.copy(at.clone().multiplyScalar(1.06));
    layer.add(tag);

    // The line of sight, for the satellites in use.
    if (s.used) {
      layer.add(new THREE.Line(
        new THREE.BufferGeometry().setFromPoints([home, at]),
        new THREE.LineBasicMaterial({ color, transparent: true, opacity: 0.35 }),
      ));
    }

    // The orbit: the plane through the Earth's center, here, and where
    // it was; drawn for the satellites in use, and none for one that
    // has barely moved, which is geostationary or not seen long enough.
    if (!s.used || !s.earlier) continue;
    const before = place(f, s.earlier[0], s.earlier[1], km);
    const normal = cross(now, before);
    if (norm(normal) / (km * km) < Math.sin(0.5 * RAD)) continue;
    const n = unit(normal);
    if (rings.some((r) => r.km === km && Math.abs(dot(r.n, n)) > Math.cos(4 * RAD))) continue;
    rings.push({ km, n });
    const u = unit(now);
    const v = cross(n, u);
    const points = [];
    for (let a = 0; a <= 360; a += 3) {
      const p = add(u.map((x) => x * Math.cos(a * RAD)), v, Math.sin(a * RAD));
      points.push(toThree(THREE, p, drawn(km)));
    }
    layer.add(new THREE.Line(
      new THREE.BufferGeometry().setFromPoints(points),
      new THREE.LineBasicMaterial({ color, transparent: true, opacity: 0.4 }),
    ));
  }

  // The geostationary belt, faint, where SBAS and the like sit.
  if (receiver.satellites.some((s) => orbitKm(s) === GEO_KM)) {
    const points = [];
    for (let a = 0; a <= 360; a += 3) points.push(toThree(THREE, frame(0, a).up, drawn(GEO_KM)));
    layer.add(new THREE.Line(
      new THREE.BufferGeometry().setFromPoints(points),
      new THREE.LineDashedMaterial({ color: 0x8b929c, transparent: true, opacity: 0.25, dashSize: 0.06, gapSize: 0.06 }),
    ).computeLineDistances());
  }

  // Look at the receiver from above it, once; after, where the reader left it.
  const aim = `${lat},${lon}`;
  if (globe.aimed !== aim) {
    globe.aimed = aim;
    camera.position.copy(home.clone().normalize().multiplyScalar(5.6).add(new THREE.Vector3(0, 0.8, 0)));
    controls.target.set(0, 0, 0);
    controls.update();
  }
}

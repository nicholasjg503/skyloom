// Point cloud and textured model.
import * as T from './vendor/three.js';
import { h, icon, num, metres, bytes } from './lib.js';

const VERT = `
attribute vec4 rgbc; uniform float size, scale, lo, hi; uniform int mode; varying vec3 c;
vec3 ramp(float t){ t=clamp(t,0.,1.)*4.; vec3 a=vec3(.17,.37,.46),b=vec3(.31,.6,.54),d=vec3(.61,.77,.54),e=vec3(.9,.87,.65),f=vec3(.66,.44,.29);
  return t<1.?mix(a,b,t):t<2.?mix(b,d,t-1.):t<3.?mix(d,e,t-2.):mix(e,f,t-3.); }
void main(){ vec4 p=modelViewMatrix*vec4(position,1.); gl_Position=projectionMatrix*p;
  gl_PointSize=clamp(size*scale/-p.z,1.5,24.);
  float k=floor(rgbc.w*255.+.5);
  c = mode==0 ? rgbc.rgb : mode==1 ? ramp((position.z-lo)/(hi-lo)) : k==2. ? vec3(.72,.52,.33) : k==6. ? vec3(.86,.35,.25) : k>=3.&&k<=5. ? vec3(.36,.65,.36) : vec3(.62,.68,.69); }`;
const FRAG = `varying vec3 c; void main(){ vec2 q=gl_PointCoord-.5; if(dot(q,q)>.25) discard; gl_FragColor=vec4(c,1.); }`;

export async function start(box, stage, panel, base) {
  const gl = new T.WebGLRenderer({ antialias: false, powerPreference: 'high-performance' });
  gl.setPixelRatio(Math.min(devicePixelRatio, 2)); gl.setClearColor(0x22312f); box.append(gl.domElement);
  gl.domElement.setAttribute('role', 'img'); gl.domElement.setAttribute('aria-label', '3D view. Drag to turn, scroll to zoom, right-drag to move.');
  const cam = new T.PerspectiveCamera(50, 1, .5, 1e5); cam.up.set(0, 0, 1);
  const ctl = new T.OrbitControls(cam, gl.domElement); ctl.maxPolarAngle = Math.PI * .98; ctl.zoomToCursor = true; ctl.screenSpacePanning = false;
  const scene = new T.Scene(), marks = new T.Group(); scene.add(marks);
  let dirty = true, on = true, dead = false, mode = null, pts = null, count = 0, budget = Infinity, moving = 0, frame = 0, last = 0, mesh = null, colour = 0, aborter = null;
  const note = h('div.tip', { hidden: true }); stage.append(note);
  const say = t => { note.hidden = !t; note.textContent = t || ''; };
  const wake = () => { dirty = true; }; ctl.addEventListener('change', () => { moving = performance.now(); wake(); });
  const fit = () => { const w = box.clientWidth, H = box.clientHeight; if (!w || !H) return; gl.setSize(w, H, false); gl.domElement.style.cssText = 'width:100%;height:100%;display:block;touch-action:none'; cam.aspect = w / H; cam.updateProjectionMatrix(); if (pts) pts.material.uniforms.scale.value = gl.domElement.height / 2 / Math.tan(cam.fov * Math.PI / 360); wake(); };
  const ro = new ResizeObserver(fit); ro.observe(box);
  const frameBox = b => { const c = b.getCenter(new T.Vector3()), s = b.getSize(new T.Vector3()), r = Math.max(s.x, s.y) || 10; ctl.target.copy(c); cam.position.set(c.x - r * .35, c.y - r * .75, c.z + r * .7); cam.near = r / 5000; cam.far = r * 20; cam.updateProjectionMatrix(); ctl.update(); wake(); };

  const loop = now => {
    if (dead) return; requestAnimationFrame(loop);
    if (!on) return;
    // Draw fewer points while moving if the graphics card is slow. The file is
    // shuffled, so any number of leading points covers the whole site.
    if (pts && mode === 'cloud') {
      const busy = now - moving < 160;
      if (busy && frame && now - last < 400) { const ms = now - last; if (ms > 40) budget = Math.max(3e5, Math.min(budget, count) * .75); else if (ms < 20) budget = Math.min(count, budget * 1.1); }
      const n = busy ? Math.min(count, budget) : count; if (pts.geometry.drawRange.count !== n) { pts.geometry.setDrawRange(0, n); dirty = true; }
    }
    if (dirty) { dirty = false; gl.render(scene, cam); frame = 1; } else frame = 0;
    last = now;
  };
  requestAnimationFrame(loop);

  async function loadCloud() {
    const max = /Android|iPhone|iPad|Mobile/i.test(navigator.userAgent) ? 3e6 : 12e6;
    aborter = new AbortController();
    const r = await fetch(`${base}/3d/cloud`, { headers: { range: `bytes=0-${64 + max * 16 - 1}` }, signal: aborter.signal });
    if (!r.ok) throw new Error('The point cloud could not be loaded');
    const rd = r.body.getReader(); let head = new Uint8Array(0);
    while (head.length < 64) { const { value, done } = await rd.read(); if (done) throw new Error('The point cloud file is damaged'); const j = new Uint8Array(head.length + value.length); j.set(head); j.set(value, head.length); head = j; }
    const v = new DataView(head.buffer), total = Math.min(max, Number(v.getBigUint64(8, true))), ext = [40, 44, 48].map(o => v.getFloat32(o, true));
    const raw = new Uint8Array(total * 16), P = new Float32Array(total * 3), C = new Uint8Array(total * 4), F = new Float32Array(raw.buffer);
    let got = 0, made = 0;
    const g = new T.BufferGeometry(), pa = new T.BufferAttribute(P, 3), ca = new T.BufferAttribute(C, 4, true);
    g.setAttribute('position', pa); g.setAttribute('rgbc', ca); g.setDrawRange(0, 0);
    const mat = new T.ShaderMaterial({ vertexShader: VERT, fragmentShader: FRAG, uniforms: { size: { value: .1 }, scale: { value: 1 }, lo: { value: 0 }, hi: { value: ext[2] }, mode: { value: colour } } });
    pts = new T.Points(g, mat); pts.frustumCulled = false; scene.add(pts); pts.visible = mode === 'cloud'; fit();
    const push = () => {
      const n = Math.floor(got / 16); if (n === made) return;
      for (let i = made; i < n; i++) { const a = i * 4, b = i * 16; P[i * 3] = F[a]; P[i * 3 + 1] = F[a + 1]; P[i * 3 + 2] = F[a + 2]; C[a] = raw[b + 12]; C[a + 1] = raw[b + 13]; C[a + 2] = raw[b + 14]; C[a + 3] = raw[b + 15]; }
      pa.addUpdateRange(made * 3, (n - made) * 3); pa.needsUpdate = true; ca.addUpdateRange(made * 4, (n - made) * 4); ca.needsUpdate = true;
      if (!made) { const z = []; for (let i = 0; i < Math.min(n, 20000); i++) z.push(P[i * 3 + 2]); z.sort((a, b) => a - b); mat.uniforms.lo.value = z[z.length * .02 | 0]; mat.uniforms.hi.value = z[z.length * .98 | 0]; frameBox(new T.Box3(new T.Vector3(0, 0, mat.uniforms.lo.value), new T.Vector3(ext[0], ext[1], mat.uniforms.hi.value))); }
      made = count = budget = n; mat.uniforms.size.value = point * Math.sqrt(ext[0] * ext[1] / n); wake();
    };
    const take = c => { const m = Math.min(c.length, raw.length - got); raw.set(m === c.length ? c : c.subarray(0, m), got); got += m; };
    take(head.subarray(64)); let t0 = 0;
    // three.js uploads whole buffers the first time, so start once something is there.
    for (; ;) { const { value, done } = await rd.read(); if (value) take(value); const now = performance.now(); if (done || got >= raw.length || (now - t0 > 250 && got > 3.2e6)) { push(); t0 = now; if (mode === 'cloud') say(got < raw.length && !done ? `Loading points, ${bytes(got)} of ${bytes(raw.length)}` : ''); } if (done || got >= raw.length) break; }
    say('');
  }
  async function loadModel() {
    say('Loading the 3D model');
    const l = new T.GLTFLoader(), d = new T.DRACOLoader(); d.setDecoderPath('/vendor/draco/'); l.setDRACOLoader(d);
    try { const g = await l.loadAsync(`${base}/textured_model/`); mesh = g.scene; } catch { throw new Error('The 3D model could not be loaded'); } finally { say(''); d.dispose(); }
    const b0 = new T.Box3().setFromObject(mesh), s0 = b0.getSize(new T.Vector3());
    if (s0.y < s0.z || s0.y < s0.x) { if (s0.y <= s0.z) mesh.rotation.x = Math.PI / 2; } // y-up files
    mesh.traverse(o => { if (o.isMesh) { const m = o.material; o.material = new T.MeshBasicMaterial({ map: m.map || null, vertexColors: m.vertexColors, side: T.DoubleSide }); } });
    scene.add(mesh); mesh.updateMatrixWorld(true);
  }

  // Measuring between two points
  let first = null, armed = false;
  const out = h('div'), mbtn = h('button.btn', { 'aria-pressed': 'false', onclick: () => { armed = !armed; first = null; marks.clear(); out.replaceChildren(); mbtn.setAttribute('aria-pressed', armed); say(armed ? 'Click two points' : ''); wake(); } }, icon('line'), 'Distance');
  const hit = e => {
    const q = gl.domElement.getBoundingClientRect(), x = (e.clientX - q.left) / q.width * 2 - 1, y = 1 - (e.clientY - q.top) / q.height * 2;
    if (mode === 'model') { const r = new T.Raycaster(); r.setFromCamera(new T.Vector2(x, y), cam); return r.intersectObject(mesh, true)[0]?.point; }
    const m = new Float64Array(cam.projectionMatrix.clone().multiply(cam.matrixWorldInverse).elements), P = pts.geometry.attributes.position.array, rx = 12 / q.width, ry = 12 / q.height; let best = -1, near = Infinity;
    for (let i = 0; i < count; i++) { const a = P[i * 3], b = P[i * 3 + 1], c = P[i * 3 + 2], w = m[3] * a + m[7] * b + m[11] * c + m[15]; if (w <= 0 || w > near) continue; if (Math.abs((m[0] * a + m[4] * b + m[8] * c + m[12]) / w - x) < rx && Math.abs((m[1] * a + m[5] * b + m[9] * c + m[13]) / w - y) < ry) { near = w; best = i; } }
    return best < 0 ? null : new T.Vector3(P[best * 3], P[best * 3 + 1], P[best * 3 + 2]);
  };
  const dot = p => { const g = new T.BufferGeometry(); g.setAttribute('position', new T.BufferAttribute(new Float32Array(p.flatMap(v => v.toArray())), 3)); return g; };
  let down = null; gl.domElement.addEventListener('pointerdown', e => { down = [e.clientX, e.clientY]; });
  gl.domElement.addEventListener('pointerup', e => {
    if (!armed || !down || Math.hypot(e.clientX - down[0], e.clientY - down[1]) > 5) return;
    const p = hit(e); if (!p) return; if (!first) { marks.clear(); first = p; say('Click the second point'); } else {
      const l = new T.Line(dot([first, p]), new T.LineBasicMaterial({ color: 0xff6a3d, depthTest: false })); l.renderOrder = 9; marks.add(l);
      out.replaceChildren(h('div.result', {}, h('div.big', {}, metres(first.distanceTo(p))), h('dl', {}, h('dt', {}, 'Across'), h('dd', {}, metres(Math.hypot(p.x - first.x, p.y - first.y))), h('dt', {}, 'Height difference'), h('dd', {}, metres(p.z - first.z))))); first = null; say('Click two points');
    } wake();
  });

  let point = 1.3;
  const cloudTools = h('div.stack', {}, h('label.f', {}, 'Colour by', h('select', { onchange: e => { colour = +e.target.value; if (pts) pts.material.uniforms.mode.value = colour; wake(); } }, ['Photo colours', 'Height', 'Class (ground and other)'].map((n, i) => h('option', { value: i }, n)))),
    h('label.f', {}, 'Point size', h('input', { type: 'range', min: .5, max: 4, step: .1, value: String(point), oninput: e => { const v = +e.target.value; if (pts) pts.material.uniforms.size.value *= v / point; point = v; wake(); } })));
  panel.append(h('section', {}, h('h2', {}, '3D view'), h('p.small.soft', {}, 'Drag to turn, scroll to zoom, right-drag or use two fingers to move.'), cloudTools, h('div.row', {}, mbtn, h('button.btn', { onclick: () => { const b = mode === 'model' && mesh ? new T.Box3().setFromObject(mesh) : null; if (b) frameBox(b); else if (pts) { const u = pts.material.uniforms; pts.geometry.computeBoundingBox(); const q = pts.geometry.boundingBox; frameBox(new T.Box3(new T.Vector3(q.min.x, q.min.y, u.lo.value), new T.Vector3(q.max.x, q.max.y, u.hi.value))); } } }, 'Show all')), out));

  let loading = {};
  return {
    async show(m) {
      on = true; mode = m; cloudTools.hidden = m !== 'cloud'; marks.clear(); out.replaceChildren(); first = null; fit();
      if (pts) pts.visible = m === 'cloud'; if (mesh) mesh.visible = m === 'model'; wake();
      const again = m === 'cloud' ? pts : mesh;
      await (loading[m] ??= (m === 'cloud' ? loadCloud() : loadModel()).catch(e => { loading[m] = null; say(''); if (e.name !== 'AbortError') throw e; }));
      if (mode !== m) { if (mesh) mesh.visible = mode === 'model'; return; }
      if (m === 'model' && mesh) { mesh.visible = true; if (pts) pts.visible = false; frameBox(new T.Box3().setFromObject(mesh)); }
      else if (again && m === 'cloud') frameBox(new T.Box3(new T.Vector3(0, 0, pts.material.uniforms.lo.value), new T.Vector3().copy(ctl.target).multiplyScalar(0).add(new T.Vector3(...sizeOf())))) ;
      wake();
    },
    pause() { on = false; say(''); }, close() { dead = true; aborter?.abort(); ro.disconnect(); gl.dispose(); note.remove(); pts?.geometry.dispose(); },
  };
  function sizeOf() { pts.geometry.computeBoundingBox(); const b = pts.geometry.boundingBox; return [b.max.x, b.max.y, pts.material.uniforms.hi.value]; }
}

// The map page: layers, measuring, contours, downloads and sharing.
import * as L from './vendor/leaflet.js';
import { h, icon, api, toast, guard, modal, formBox, field, num, sized, metres, areaText, count, day } from './lib.js';
import { ctx, header } from './app.js';

const NAMES = { orthophoto: 'Orthophoto', dsm: 'Surface height', dtm: 'Terrain height', plants: 'Plant health' };
const FILES = { 'orthophoto.tif': 'Orthophoto (GeoTIFF)', 'dsm.tif': 'Surface model (GeoTIFF)', 'dtm.tif': 'Terrain model (GeoTIFF)', 'georeferenced_model.laz': 'Point cloud (LAZ)', 'textured_model.glb': '3D model (GLB)', 'shots.geojson': 'Photo positions (GeoJSON)', 'cameras.json': 'Lens calibration (JSON)', 'stats.json': 'Statistics (JSON)', 'report.pdf': 'Report (PDF)', 'all.zip': 'Everything (ZIP)' };

/** Metres per degree on the WGS84 ellipsoid at a latitude. */
function scale(lat) {
  const s = Math.sin(lat * Math.PI / 180), w = 1 - 0.00669437999014 * s * s, r = Math.PI / 180 * 6378137;
  return [r * Math.cos(lat * Math.PI / 180) / Math.sqrt(w), r * (1 - 0.00669437999014) / w ** 1.5];
}
const dist = (a, b) => { const [x, y] = scale((a.lat + b.lat) / 2); return Math.hypot((b.lng - a.lng) * x, (b.lat - a.lat) * y); };
const area = p => { const o = p[0], [x, y] = scale(o.lat), q = p.map(c => [(c.lng - o.lng) * x, (c.lat - o.lat) * y]); return Math.abs(q.reduce((s, c, i) => { const d = q[(i + 1) % q.length]; return s + c[0] * d[1] - d[0] * c[1]; }, 0) / 2); };

export async function open(page, pid, id) {
  const base = `projects/${pid}/tasks/${id}`, t = await api(base), has = a => t.available_assets.includes(a);
  const layers = ['orthophoto', 'dsm', 'dtm'].filter(l => has(l + '.tif'));
  const cloud = has('georeferenced_model.laz'), model = has('textured_model.glb');
  const canvas = h('div.canvas'), stage = h('main.stage', { 'aria-label': 'Map' }, canvas);
  const panel = h('aside.panel', { 'aria-label': 'Map tools' });
  const crumb = ctx.me ? { href: `/project/${pid}`, text: t.name } : null;
  const ok = page(t.name, header(crumb, !ctx.me && h('span.crumb', {}, t.name), t.can_edit && h('button.btn', { onclick: () => share(base, t) }, icon('share'), h('span.lbl', {}, 'Share'))), h('div.view', {}, stage, panel));
  if (!ok) return;
  if (matchMedia('(max-width:820px)').matches) panel.classList.add('shut');
  const toggle = h('button.btn.panel-toggle', { onclick: () => { panel.classList.toggle('shut'); toggle.textContent = panel.classList.contains('shut') ? 'Show details and tools' : 'Hide details and tools'; } }, 'Show details and tools');

  if (t.status !== 40 || (!layers.length && !cloud && !model)) {
    canvas.replaceWith(h('div.empty', { style: 'margin:40px' }, h('h2', { style: 'color:#fff' }, 'This map is not ready to view')));
    panel.append(toggle, facts(t)); return;
  }
  const flat = layers.length ? map2d(canvas, stage, t, base, layers) : null;
  const tools2d = h('div', {}, flat?.panel), tools3d = h('div', { hidden: true });
  panel.append(toggle, facts(t), tools2d, tools3d, downloads(t, base, layers));

  let space = null;
  if (cloud || model) {
    const box = h('div.canvas', { hidden: true }); stage.append(box);
    const pick = async mode => {
      bar.querySelectorAll('button').forEach(b => b.setAttribute('aria-pressed', b.dataset.m === mode));
      const two = mode === '2d'; box.hidden = two; canvas.hidden = !two; tools2d.hidden = !two; tools3d.hidden = two;
      flat?.active(two);
      if (two) { space?.pause(); return; }
      try { space ??= await (await import('./space.js')).start(box, stage, tools3d, `/api/${base}`); await space.show(mode); }
      catch (e) { toast(e.message, true); }
    };
    const b = (m, n) => h('button.btn', { 'data-m': m, 'aria-pressed': 'false', onclick: () => pick(m) }, n);
    const bar = h('div.mode', { role: 'group', 'aria-label': 'View' }, flat && b('2d', 'Map'), cloud && b('cloud', 'Points'), model && b('model', '3D model'));
    stage.append(bar);
    pick(flat ? '2d' : cloud ? 'cloud' : 'model');
  }
  return () => { flat?.close(); space?.close(); };
}

function facts(t) {
  const s = t.statistics || {}, dl = [];
  const add = (k, v) => v && dl.push(h('dt', {}, k), h('dd', {}, v));
  add('Area', s.area > 0 && areaText(s.area)); add('Detail', s.gsd > 0 && `${num(s.gsd, 2)} cm per pixel`);
  add('Photos used', s.photos_total > 0 ? `${num(s.photos_placed)} of ${num(s.photos_total)}` : t.images_count > 0 && num(t.images_count));
  add('Points', s.pointcloud?.points > 0 && num(s.pointcloud.points));
  const g = s.gcp_errors?.rms || s.gcp_errors, p = s.gps_errors?.rms;
  if (g && isFinite(g.x)) add('Control point error', `${metres(Math.hypot(g.x, g.y))} flat, ${metres(g.z)} height`);
  else if (p && isFinite(p.x)) add('Fit to photo GPS', `${metres(Math.hypot(p.x, p.y))} flat, ${metres(p.z)} height`);
  add('Coordinates', t.epsg && `EPSG:${t.epsg}`); add('Created', day(t.created_at));
  return h('section', {}, h('h2', {}, 'About this map'), h('dl', {}, dl));
}

function downloads(t, base, layers) {
  return h('section', {}, h('h2', {}, 'Downloads'), h('div.files', {}, t.available_assets.map(a => h('a', { href: `/api/${base}/download/${a}`, download: true }, FILES[a] || a, icon('down')))),
    layers.length ? h('button.btn', { onclick: () => convert(base, layers) }, 'Convert to another format') : null);
}

function convert(base, layers) {
  const fmt = h('select', { name: 'format' }, [['gtiff', 'GeoTIFF'], ['gtiff-rgb', 'GeoTIFF, colours as shown'], ['jpg', 'JPEG picture'], ['png', 'PNG picture']].map(([v, n]) => h('option', { value: v }, n)));
  return formBox('Convert to another format', [h('label.f', {}, 'Layer', h('select', { name: 'layer' }, layers.map(l => h('option', { value: l }, NAMES[l])))), h('label.f', {}, 'Format', fmt),
    field('Coordinate system', 'epsg', { inputmode: 'numeric', placeholder: 'EPSG code, for example 2193' }, 'Leave empty to keep the current one.')], 'Convert and download', async f => {
      const b = { format: f.get('format') }, e = f.get('epsg').replace(/^epsg:/i, '').trim();
      if (e) { if (!/^\d+$/.test(e)) throw new Error('Enter the EPSG code as a number, for example 2193'); b.epsg = +e; }
      if (f.get('layer') !== 'orthophoto' && b.format !== 'gtiff') Object.assign(b, { color_map: 'terrain', hillshade: 1 });
      const { celery_task_id: id } = await api(`${base}/${f.get('layer')}/export`, b);
      for (; ;) { const r = await api(`workers/check/${id}`); if (r.error) throw new Error(r.error); if (r.ready) break; await new Promise(r => setTimeout(r, 400)); }
      const a = h('a', { href: `/api/workers/get/${id}`, download: '' }); document.body.append(a); a.click(); a.remove();
    });
}

function share(base, t) {
  return modal('Share this map', () => {
    const url = location.origin + location.pathname, link = h('input', { value: url, readonly: true, 'aria-label': 'Link', onfocus: e => e.target.select() });
    const box = h('div.row', { hidden: !t.public }, h('div.grow', {}, link), h('button.btn', { onclick: async () => { try { await navigator.clipboard.writeText(url); toast('Link copied'); } catch { link.focus(); toast('Press Ctrl+C to copy the link'); } } }, 'Copy link'));
    const c = h('input', { type: 'checkbox', checked: t.public, onchange: guard(async () => { const want = c.checked; c.checked = t.public; await api(base, { public: want }, 'PATCH'); t.public = c.checked = want; box.hidden = !want; }) });
    return h('div.stack', {}, h('label.c', {}, c, 'Anyone with the link can view and download this map'), box);
  });
}

function map2d(el, stage, t, base, layers) {
  const [w, s, e, n] = t.extent || [-180, -80, 180, 80], box = L.latLngBounds([s, w], [n, e]);
  const map = L.map(el, { maxZoom: 26, zoomSnap: .5, preferCanvas: true, attributionControl: true });
  map.attributionControl.setPrefix(false); L.control.scale({ imperial: false, position: 'bottomleft' }).addTo(map);
  map.fitBounds(box, { padding: [16, 16] });
  const wide = devicePixelRatio > 1;
  const bases = {
    map: L.tileLayer('https://tile.openstreetmap.org/{z}/{x}/{y}.png', { maxNativeZoom: 19, maxZoom: 26, attribution: '© OpenStreetMap contributors' }),
    satellite: L.tileLayer('https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{z}/{y}/{x}', { maxNativeZoom: 18, maxZoom: 26, attribution: 'Imagery © Esri, Maxar, Earthstar Geographics' }),
  };
  let ground = localStorage.ground ?? 'map'; bases[ground]?.addTo(map);

  // Layers
  let cur = null, tile = null, opacity = 1; const metas = {}, look = { dsm: { color_map: 'terrain', hillshade: 1 }, dtm: { color_map: 'terrain', hillshade: 1 }, plants: { color_map: 'vigour' }, orthophoto: {} };
  const legend = h('div.layer');
  const source = l => l === 'plants' ? 'orthophoto' : l;
  const query = o => new URLSearchParams(Object.entries(o).filter(([, v]) => v !== '' && v != null)).toString();
  const meta = async (l, f) => metas[l + (f || '')] ??= await api(`${base}/${source(l)}/metadata${f ? '?' + query({ formula: f }) : ''}`);
  const paint = () => {
    const l = cur, q = query(look[l]), old = tile, m = metas[source(l)];
    tile = L.tileLayer(`/api/${base}/${source(l)}/tiles/{z}/{x}/{y}${wide ? '@2x' : ''}?${q}`, { bounds: box, minZoom: 0, maxNativeZoom: Math.min(26, m.maxzoom), maxZoom: 26, opacity, zIndex: 5, updateWhenZooming: false }).addTo(map);
    if (old) { const gone = () => map.removeLayer(old); tile.once('load', gone); setTimeout(gone, 1500); }
  };
  const pick = guard(async l => {
    cur = l; await meta(source(l));
    if (l === 'orthophoto') { legend.replaceChildren(); return cur === l && paint(); }
    const k = look[l]; if (l === 'plants') k.formula ??= metas.orthophoto.algorithms[0].expr;
    const m = await meta(l, k.formula); if (cur !== l) return;
    const st = m.statistics['1'], auto = st.percentiles, [lo, hi] = k.rescale ? k.rescale.split(',').map(Number) : auto, ramp = m.color_maps.find(c => c.key === k.color_map);
    k.rescale ??= auto.map(v => +v.toFixed(3)).join(',');
    const redo = () => pick(l), dp = l === 'plants' ? 2 : 1;
    const end = (v, i) => h('input', { type: 'number', step: 'any', value: v.toFixed(dp), 'aria-label': i ? 'Highest value shown' : 'Lowest value shown', onchange: ev => { const r = [lo, hi]; r[i] = +ev.target.value; if (r[0] < r[1]) { k.rescale = r.join(','); redo(); } } });
    legend.replaceChildren(...[
      l === 'plants' && h('label.f', {}, 'Index', h('select', { value: k.formula, onchange: ev => { k.formula = ev.target.value; delete k.rescale; redo(); } }, metas.orthophoto.algorithms.map(a => h('option', { value: a.expr, selected: a.expr === k.formula }, `${a.id}: ${a.help}`)))),
      h('div.ramp', { style: `background:linear-gradient(90deg,${ramp.colors.join(',')})` }),
      h('div.row', { style: 'flex-wrap:nowrap' }, h('div.grow', { style: 'flex-basis:60px' }, end(lo, 0)), h('span.soft', {}, l === 'plants' ? 'to' : 'to'), h('div.grow', { style: 'flex-basis:60px' }, end(hi, 1)), l !== 'plants' && h('span.soft', {}, 'm')),
      h('div.row', {}, h('select.grow', { 'aria-label': 'Colours', onchange: ev => { k.color_map = ev.target.value; redo(); } }, m.color_maps.map(c => h('option', { value: c.key, selected: c.key === k.color_map }, c.key[0].toUpperCase() + c.key.slice(1)))),
        l !== 'plants' && h('label.c', {}, h('input', { type: 'checkbox', checked: +k.hillshade > 0, onchange: ev => { k.hillshade = ev.target.checked ? 1 : 0; redo(); } }), 'Shading'))].filter(Boolean));
    paint();
  });
  const radio = (g, v, n, on, f) => h('label.c', {}, h('input', { type: 'radio', name: g, checked: on, onchange: () => f(v) }), n);
  const all = [...layers, ...(layers.includes('orthophoto') ? ['plants'] : [])];
  const layerBox = h('section', {}, h('h2', {}, 'Layer'), h('div', { role: 'radiogroup', 'aria-label': 'Layer' }, all.map((l, i) => radio('layer', l, NAMES[l], !i, pick))), legend,
    h('label.f', {}, 'Opacity', h('input', { type: 'range', min: 0, max: 1, step: .05, value: '1', oninput: ev => { opacity = +ev.target.value; tile?.setOpacity(opacity); } })),
    h('div.row', { role: 'radiogroup', 'aria-label': 'Background' }, [['map', 'Street map'], ['satellite', 'Satellite'], ['none', 'Plain']].map(([v, n]) => radio('ground', v, n, v === ground, v => { bases[ground]?.remove(); ground = localStorage.ground = v; bases[v]?.addTo(map).bringToBack(); }))));
  pick(all[0]);

  // Photos
  let cams = null; const camBtn = h('button.btn', { 'aria-pressed': 'false', hidden: !t.available_assets.includes('shots.geojson'), onclick: guard(async () => {
    if (cams && map.hasLayer(cams)) { cams.remove(); return camBtn.setAttribute('aria-pressed', false); }
    if (!cams) {
      const g = await api(`${base}/assets/odm_report/shots.geojson`), photos = new Set(await api(`${base}/images`));
      cams = L.geoJSON(g, { pointToLayer: (f, c) => L.circleMarker(c, { radius: 5, weight: 2, color: '#fff', fillColor: '#c93f14', fillOpacity: 1 }) });
      cams.bindPopup(l => { const p = l.feature.properties, u = `/api/${base}/images`; return h('div', {}, photos.has(p.filename) && h('a', { href: `${u}/download/${encodeURIComponent(p.filename)}`, download: true, title: 'Download the photo' }, h('img', { src: `${u}/thumbnail/${encodeURIComponent(p.filename)}?size=640`, alt: '', style: p.width ? `aspect-ratio:${p.width}/${p.height}` : '' })), h('strong', {}, p.filename), h('div', {}, `${num(l.feature.geometry.coordinates[2], 1)} m height`)); }, { maxWidth: 300 });
    }
    cams.addTo(map); camBtn.setAttribute('aria-pressed', true);
  }) }, icon('cam'), 'Photos');

  // Drawing
  const out = h('div.stack'), marks = L.layerGroup().addTo(map); let stop = null;
  const style = { color: '#ff6a3d', weight: 3, fillOpacity: .18, interactive: false };
  const clear = () => { stop?.(); marks.clearLayers(); out.replaceChildren(); };
  function draw(poly, btn, done) {
    if (btn.getAttribute('aria-pressed') === 'true') return clear();
    clear(); btn.setAttribute('aria-pressed', true); el.classList.add('draw'); map.doubleClickZoom.disable();
    const p = [], shape = (poly ? L.polygon([], style) : L.polyline([], style)).addTo(marks);
    const tip = h('div.tip', { role: 'status' }, poly ? 'Click around the area. Double-click to finish.' : 'Click along the line. Double-click to finish.'); stage.append(tip);
    const see = cur => { const q = cur ? [...p, cur] : p; shape.setLatLngs(q); if (q.length > (poly ? 2 : 1)) tip.textContent = (poly ? areaText(area(q)) : metres(q.slice(1).reduce((s, c, i) => s + dist(q[i], c), 0))) + '. Double-click to finish.'; };
    const click = ev => { const l = p[p.length - 1]; if (l && map.latLngToContainerPoint(l).distanceTo(ev.containerPoint) < 5) return; p.push(ev.latlng); L.circleMarker(ev.latlng, { radius: 4, color: '#fff', weight: 2, fillColor: '#c93f14', fillOpacity: 1, interactive: false }).addTo(marks); see(); };
    const move = ev => p.length && see(ev.latlng), key = ev => { if (ev.key === 'Escape') clear(); if (ev.key === 'Enter') finish(); };
    const finish = () => { if (p.length < (poly ? 3 : 2)) return; stop(); shape.setLatLngs(p); done(p); };
    map.on({ click, mousemove: move, dblclick: finish }); addEventListener('keydown', key);
    stop = () => { map.off({ click, mousemove: move, dblclick: finish }); removeEventListener('keydown', key); tip.remove(); btn.setAttribute('aria-pressed', false); el.classList.remove('draw'); setTimeout(() => map.doubleClickZoom.enable(), 300); stop = null; };
  }
  const pt = p => p.map(c => [c.lng, c.lat]), dem = layers.includes('dsm') || layers.includes('dtm');
  const result = (...k) => { out.replaceChildren(h('div.result', {}, k, h('button.btn', { onclick: clear }, 'Clear'))); out.scrollIntoView({ block: 'nearest' }); };
  const lineBtn = h('button.btn', { 'aria-pressed': 'false', onclick: () => draw(false, lineBtn, async p => {
    const len = p.slice(1).reduce((s, c, i) => s + dist(p[i], c), 0), slot = h('div', {}, dem ? h('span.soft', {}, 'Reading heights…') : null);
    result(h('div', {}, h('div.soft', {}, 'Distance'), h('div.big', {}, metres(len))), slot);
    if (dem) try { slot.replaceChildren(profile(await api(`${base}/measure/profile`, { line: pt(p) }), p, marks)); } catch (x) { slot.replaceChildren(h('p.err', {}, x.message)); }
  }) }, icon('line'), 'Distance');
  const areaBtn = h('button.btn', { 'aria-pressed': 'false', onclick: () => draw(true, areaBtn, async p => {
    const per = p.reduce((s, c, i) => s + dist(c, p[(i + 1) % p.length]), 0), vol = h('div.stack');
    const go = async () => { vol.replaceChildren(h('span.soft', {}, 'Working out the volume…')); try {
      const v = await api(`${base}/measure/volume`, { area: { type: 'Polygon', coordinates: [[...pt(p), pt(p)[0]]] }, base: sel.value, surface: layers.includes('dsm') ? 'dsm' : 'dtm' });
      vol.replaceChildren(h('dl', {}, h('dt', {}, 'Above the base'), h('dd', {}, `${sized(v.above)} m³`), h('dt', {}, 'Below the base'), h('dd', {}, `${sized(v.below)} m³`), h('dt', {}, 'Difference'), h('dd', {}, `${sized(v.net)} m³`)), v.missing_area > v.area * .02 ? h('p.small.err', {}, `${areaText(v.missing_area)} of this area has no height data and is left out.`) : '');
    } catch (x) { vol.replaceChildren(h('p.err', {}, x.message)); } };
    const sel = h('select', { onchange: go }, [['plane', 'Sloped, fitted to the outline'], ['average', 'Level, average of the outline'], ['lowest', 'Level, lowest of the outline']].map(([v, n]) => h('option', { value: v }, n)));
    result(h('div', {}, h('div.soft', {}, 'Area'), h('div.big', {}, areaText(area(p))), h('div.soft', {}, `${metres(per)} around`)), dem ? h('label.f', {}, 'Volume base', sel) : null, vol);
    if (dem) go();
  }) }, icon('area'), 'Area, volume');
  let lines = null; const conBtn = h('button.btn', { 'aria-pressed': 'false', hidden: !dem, onclick: () => {
    if (lines) { lines.remove(); lines = null; return conBtn.setAttribute('aria-pressed', false); }
    formBox('Contour lines', [field('Interval in metres', 'interval', { value: '1', inputmode: 'decimal', required: true }), layers.includes('dsm') && layers.includes('dtm') ? h('label.f', {}, 'Follow', h('select', { name: 'l' }, h('option', { value: 'dtm' }, 'Terrain'), h('option', { value: 'dsm' }, 'Surface, with buildings and trees'))) : null], 'Draw contours', async f => {
      const l = f.get('l') || (layers.includes('dtm') ? 'dtm' : 'dsm'), iv = +String(f.get('interval')).replace(',', '.'), url = `${base}/${l}/contours?interval=${iv}`, g = await api(url), major = iv * 5;
      lines = L.layerGroup([L.geoJSON(g, { interactive: true, style: x => ({ color: '#fff', weight: 3.4, opacity: .5 }) }), L.geoJSON(g, { style: x => ({ color: '#5b3a1a', weight: Math.abs(x.properties.level / major - Math.round(x.properties.level / major)) < 1e-6 ? 2.2 : 1 }) }).bindTooltip(x => `${num(x.feature.properties.level, 2)} m`, { sticky: true, className: 'mark-label' })]).addTo(map);
      conBtn.setAttribute('aria-pressed', true); conFile.href = `/api/${url}&download=1`; conFile.hidden = false;
    });
  } }, icon('contour'), 'Contours');
  const conFile = h('a.btn.wide', { download: true, hidden: true }, icon('down'), 'Save contours (GeoJSON)');
  const tools = h('section', {}, h('h2', {}, 'Measure and overlay'), h('div.tools', {}, lineBtn, areaBtn, conBtn, camBtn, conFile), out);
  return { panel: [layerBox, tools], active: on => { if (on) map.invalidateSize(); else stop?.(); }, close: () => { stop?.(); map.remove(); } };
}

/** Height along a line: surface and terrain, with a readout that follows the pointer. */
function profile(d, pts, marks) {
  const W = 300, H = 150, l = 38, r = 6, t = 8, b = 22, S = 'http://www.w3.org/2000/svg', x = d.distance, keys = ['dsm', 'dtm'].filter(k => d[k]?.some(v => v != null));
  if (!keys.length) return h('p.soft', {}, 'There are no heights along this line.');
  const all = keys.flatMap(k => d[k].filter(v => v != null)); let lo = Math.min(...all), hi = Math.max(...all); if (hi - lo < 1) { const m = (hi + lo) / 2; lo = m - .5; hi = m + .5; }
  const step = [.1, .2, .5, 1, 2, 5, 10, 20, 50, 100, 200, 500, 1000].find(s => (hi - lo) / s <= 4) || 2000; lo = Math.floor(lo / step) * step; hi = Math.ceil(hi / step) * step;
  const X = v => l + (W - l - r) * v / x.at(-1), Y = v => t + (H - t - b) * (1 - (v - lo) / (hi - lo));
  const mk = (n, a, txt) => { const e = document.createElementNS(S, n); for (const k in a) e.setAttribute(k, a[k]); if (txt != null) e.textContent = txt; return e; };
  const svg = mk('svg', { viewBox: `0 0 ${W} ${H}`, class: 'chart', role: 'img', 'aria-label': `Height profile, from ${num(Math.min(...all), 1)} to ${num(Math.max(...all), 1)} metres` });
  for (let v = lo; v <= hi + 1e-9; v += step) svg.append(mk('line', { x1: l, x2: W - r, y1: Y(v), y2: Y(v), class: 'grid' }), mk('text', { x: l - 5, y: Y(v) + 3.5, 'text-anchor': 'end' }, num(v, step < 1 ? 1 : 0)));
  svg.append(mk('text', { x: l, y: H - 5 }, '0 m'), mk('text', { x: W - r, y: H - 5, 'text-anchor': 'end' }, metres(x.at(-1))));
  for (const k of [...keys].reverse()) { let p = '', pen = 'M'; d[k].forEach((v, i) => { if (v == null) pen = 'M'; else { p += `${pen}${X(x[i]).toFixed(1)} ${Y(v).toFixed(1)}`; pen = 'L'; } }); svg.append(mk('path', { d: p, class: 'l ' + k })); }
  const cur = mk('line', { y1: t, y2: H - b, class: 'cur', visibility: 'hidden' }); svg.append(cur);
  const first = keys.includes('dtm') ? 'dtm' : 'dsm', f = d[first].filter(v => v != null), rest = `${num(f[0], 1)} m at the start, ${num(f.at(-1), 1)} m at the end, ${num(f.at(-1) - f[0], 1)} m change`;
  const say = h('div.small.num', {}, rest), dot = L.circleMarker(pts[0], { radius: 6, color: '#fff', weight: 2, fillColor: '#17393b', fillOpacity: 1, interactive: false });
  const seg = [0]; pts.slice(1).forEach((p, i) => seg.push(seg[i] + dist(pts[i], p)));
  svg.onpointermove = e => { const q = svg.getBoundingClientRect(), v = Math.max(0, Math.min(1, ((e.clientX - q.left) / q.width * W - l) / (W - l - r))) * x.at(-1); let i = x.findIndex(z => z >= v); if (i < 0) i = x.length - 1;
    cur.setAttribute('x1', X(x[i])); cur.setAttribute('x2', X(x[i])); cur.setAttribute('visibility', 'visible');
    say.textContent = `${metres(x[i])}: ` + keys.map(k => `${k === 'dsm' ? 'surface' : 'terrain'} ${d[k][i] == null ? 'no data' : num(d[k][i], 2) + ' m'}`).join(', ');
    const g = x[i] / x.at(-1) * seg.at(-1); let j = seg.findIndex(z => z >= g); if (j < 1) j = 1; const a = (g - seg[j - 1]) / (seg[j] - seg[j - 1] || 1), A = pts[j - 1], B = pts[j]; dot.setLatLng([A.lat + (B.lat - A.lat) * a, A.lng + (B.lng - A.lng) * a]).addTo(marks); };
  svg.onpointerleave = () => { cur.setAttribute('visibility', 'hidden'); say.textContent = rest; dot.remove(); };
  const csv = () => { const a = h('a', { href: URL.createObjectURL(new Blob([['distance_m', ...keys.map(k => k === 'dsm' ? 'surface_m' : 'terrain_m')].join(',') + '\n' + x.map((v, i) => [v.toFixed(3), ...keys.map(k => d[k][i]?.toFixed(3) ?? '')].join(',')).join('\n')], { type: 'text/csv' })), download: 'profile.csv' }); a.click(); };
  return h('div', {}, keys.length > 1 && h('div.key', {}, h('span', {}, h('i.dsm'), 'Surface'), h('span', {}, h('i.dtm'), 'Terrain')), svg, say, h('button.btn', { style: 'margin-top:8px', onclick: csv }, 'Save heights (CSV)'));
}

import { h, icon, api, toast, guard, modal, confirmBox, formBox, field, menu, num, areaText, bytes, clock, day, count } from './lib.js';

const root = document.getElementById('app');
export const ctx = { me: null };
let leave = () => {}, turn = 0;

export function go(path, replace) { history[replace ? 'replaceState' : 'pushState'](null, '', path); route(); }
addEventListener('popstate', () => route());
document.addEventListener('click', e => {
  const a = e.target.closest?.('a[href^="/"]');
  if (!a || a.download || a.hasAttribute('download') || a.target || e.ctrlKey || e.metaKey || e.shiftKey || e.button) return;
  e.preventDefault(); go(a.getAttribute('href'));
});

async function route() {
  leave(); leave = () => {};
  document.querySelectorAll('dialog[open]').forEach(d => d.close());
  const my = ++turn, p = location.pathname.split('/').filter(Boolean);
  const page = (title, ...kids) => { if (my !== turn) return false; document.title = title ? `${title} · Skyloom` : 'Skyloom'; root.replaceChildren(...kids); return true; };
  try {
    ctx.me ??= await api('me').catch(e => { if (e.status === 401 || e.status === 403) return null; throw e; });
    if (p[0] === 'map' && p[2]) {
      const m = await import('./viewer.js');
      if (my === turn) leave = await m.open(page, +p[1], p[2]) || (() => {});
      return;
    }
    if (!ctx.me) return door(page);
    if (p[0] === 'settings') return await settings(page);
    leave = await home(page, p[0] === 'project' ? +p[1] : null) || (() => {});
  } catch (e) {
    page('', header(), h('main.main', {}, h('div.empty', {}, h('h2', {}, e.status === 404 ? 'This page does not exist, or you do not have access to it' : 'This page could not be loaded'), h('p.soft', {}, e.message),
      h('div.row', {}, h('button.btn', { onclick: route }, 'Try again'), h('a.btn', { href: '/' }, ctx.me ? 'All projects' : 'Sign in')))));
  }
}

export function header(crumb, ...extra) {
  return h('header.top', {}, crumb ? h('a.btn.icon', { href: crumb.href, 'aria-label': 'Back' }, icon('back')) : null,
    crumb ? h('span.crumb', { style: 'margin-right:auto;font-weight:620' }, crumb.text) : h('a.brand', { href: '/' }, h('img', { src: '/icon.svg', alt: '' }), 'Skyloom'),
    extra, ctx.me && !crumb ? [h('a.btn', { href: '/settings' }, icon('gear'), h('span.lbl', {}, 'Settings')),
      h('button.btn', { onclick: guard(async () => { await api('logout', {}); ctx.me = null; go('/', true); }) }, icon('out'), h('span.lbl', {}, 'Sign out'))] : null);
}

// Signing in

/** Contour lines of an invented hill, crossed by a flight plan. */
function art() {
  const c = h('canvas', { 'aria-hidden': 'true' });
  const draw = () => {
    const w = c.clientWidth, H = c.clientHeight, k = devicePixelRatio || 1, g = c.getContext('2d');
    if (!w) return;
    c.width = w * k; c.height = H * k; g.scale(k, k);
    const hills = [[.3, .35, .22, 1], [.72, .6, .28, 1.25], [.42, .85, .18, .7], [.88, .15, .2, .6], [.08, .75, .2, .55]], m = Math.max(w, H);
    const z = (x, y) => hills.reduce((s, [a, b, r, q]) => s + q * Math.exp(-(((x - a * w) ** 2 + (y - b * H) ** 2) / (r * m) ** 2) * 1.6), 0) + .05 * Math.sin(x / 47 + y / 61) + .04 * Math.sin(y / 33 - x / 71);
    const s = 7, nx = Math.ceil(w / s) + 1, ny = Math.ceil(H / s) + 1, v = [];
    for (let j = 0; j <= ny; j++) for (let i = 0; i <= nx; i++) v.push(z(i * s, j * s));
    for (let l = .08, n = 0; l < 1.8; l += .07, n++) {
      g.beginPath(); g.strokeStyle = n % 5 ? '#cfe3d62e' : '#cfe3d673'; g.lineWidth = 1;
      for (let j = 0; j < ny; j++) for (let i = 0; i < nx; i++) {
        const q = j * (nx + 1) + i, e = [[0, 0, v[q]], [1, 0, v[q + 1]], [1, 1, v[q + nx + 2]], [0, 1, v[q + nx + 1]]], o = [];
        for (let a = 0; a < 4; a++) { const A = e[a], B = e[(a + 1) % 4]; if ((A[2] < l) !== (B[2] < l)) { const f = (l - A[2]) / (B[2] - A[2]); o.push([(i + A[0] + (B[0] - A[0]) * f) * s, (j + A[1] + (B[1] - A[1]) * f) * s]); } }
        for (let a = 0; a + 1 < o.length; a += 2) { g.moveTo(...o[a]); g.lineTo(...o[a + 1]); }
      }
      g.stroke();
    }
    g.save(); g.translate(w / 2, H / 2); g.rotate(-.32);
    const W = Math.min(w, 760) * .62, Q = Math.min(H * .56, 460), rows = Math.max(3, Math.round(Q / 58)), gap = Q / (rows - 1);
    g.strokeStyle = '#ff6a3d'; g.lineWidth = 2.2; g.lineJoin = 'round'; g.beginPath();
    for (let r = 0; r < rows; r++) { const y = -Q / 2 + r * gap, L = r % 2 ? 1 : -1; g.lineTo(L * W / 2, y); g.lineTo(-L * W / 2, y); }
    g.stroke(); g.fillStyle = '#e4efe8';
    for (let r = 0; r < rows; r++) for (let x = -W / 2; x <= W / 2 + 1; x += W / 12) g.fillRect(x - 2, -Q / 2 + r * gap - 2, 4, 4);
    g.restore();
  };
  new ResizeObserver(draw).observe(c);
  return c;
}

async function door(page) {
  const { needed } = await api('setup');
  const err = h('p.err', { role: 'alert', hidden: true });
  const f = h('form.stack', { onsubmit: async e => {
    e.preventDefault(); const b = f.querySelector('.go'), d = Object.fromEntries(new FormData(f)); b.disabled = true; err.hidden = true;
    try { await api(needed ? 'setup' : 'login', d); ctx.me = null; await route(); }
    catch (x) { err.textContent = x.message; err.hidden = false; b.disabled = false; }
  } },
    h('div', {}, h('div.mark', {}, h('img', { src: '/icon.svg', alt: '' }), 'Skyloom'), h('h1', {}, needed ? 'Create the administrator account' : 'Sign in'),
      needed && h('p.soft', { style: 'margin-top:6px' }, 'This account manages the server and can add other people.')),
    field('Username', 'username', { autocomplete: 'username', required: true, autofocus: true, autocapitalize: 'none', spellcheck: 'false' }),
    field('Password', 'password', { type: 'password', autocomplete: needed ? 'new-password' : 'current-password', required: true }, needed && 'At least 8 characters.'),
    err, h('button.btn.go', {}, needed ? 'Create account' : 'Sign in'));
  if (page(needed ? 'Set up' : 'Sign in', h('main.door', {}, h('div.art', {}, art()), f))) f.elements.username.focus();
}

// Uploading

const uploads = new Map(); // task id -> {sent, total, done, count, failed, stop}
addEventListener('beforeunload', e => { if ([...uploads.values()].some(u => !u.failed)) e.preventDefault(); });

function send(url, file, on) {
  return new Promise((ok, no) => {
    const x = new XMLHttpRequest(), d = new FormData();
    d.append('images', file, file.name);
    x.open('POST', url); x.upload.onprogress = e => on(e.lengthComputable ? Math.min(file.size, e.loaded) : 0);
    x.onload = () => { if (x.status < 300) return ok(); let m = `Upload failed (${x.status})`; try { m = JSON.parse(x.responseText).detail || m; } catch { } no(Object.assign(new Error(m), { fatal: x.status >= 400 && x.status < 500 && x.status !== 408 && x.status !== 429 })); };
    x.onerror = () => no(new Error('The connection was lost'));
    x.send(d);
  });
}

/** Sends photos several at a time, then starts processing. */
async function upload(pid, id, files) {
  const base = `/api/projects/${pid}/tasks/${id}`, u = { sent: 0, total: files.reduce((s, f) => s + f.size, 0), done: 0, count: files.length };
  uploads.set(id, u);
  const queue = [...files], part = new Map();
  const worker = async () => {
    for (let f; !u.stop && (f = queue.shift());) {
      for (let n = 0; ; n++) {
        try { await send(base + '/upload', f, b => { part.set(f, b); u.sent = [...part.values()].reduce((a, c) => a + c, 0); }); part.set(f, f.size); u.done++; break; }
        catch (e) { if (e.fatal || n >= 5 || u.stop) { u.stop = true; throw e; } await new Promise(r => setTimeout(r, 1000 * 2 ** n)); }
      }
    }
  };
  try {
    await Promise.all(Array.from({ length: 4 }, worker));
    await api(`projects/${pid}/tasks/${id}/commit`, {});
    uploads.delete(id);
  } catch (e) { u.failed = e.message; toast(`Upload stopped: ${e.message}`, true); }
}

const PHOTO = /\.(jpe?g|tiff?)$/i, POINTS = /\.txt$/i;
async function filesFrom(dt) {
  const out = [], walk = async e => {
    if (e.isFile) out.push(await new Promise((a, b) => e.file(a, b)));
    else { const r = e.createReader(); for (let l; (l = await new Promise((a, b) => r.readEntries(a, b))).length;) for (const c of l) await walk(c); }
  };
  const es = [...dt.items].map(i => i.webkitGetAsEntry?.()).filter(Boolean);
  if (!es.length) return [...dt.files];
  for (const e of es) await walk(e);
  return out;
}

function picker(on) {
  let files = [];
  const say = h('p.soft', {}, 'JPEG or TIFF. Add a control point file (.txt) here too, if you have one.');
  const take = list => {
    const m = new Map(files.map(f => [f.name, f])), skip = list.filter(f => !PHOTO.test(f.name) && !POINTS.test(f.name)).length;
    list.filter(f => PHOTO.test(f.name) || POINTS.test(f.name)).forEach(f => m.set(f.name, f));
    files = [...m.values()];
    const n = files.filter(f => PHOTO.test(f.name)).length, t = files.length - n;
    say.textContent = `${count(n, 'photo')}${t ? ` and ${count(t, 'control point file')}` : ''}, ${bytes(files.reduce((s, f) => s + f.size, 0))}${skip ? `. Skipped ${count(skip, 'other file')}.` : ''}`;
    on(files, n);
  };
  const inp = h('input', { type: 'file', multiple: true, accept: '.jpg,.jpeg,.tif,.tiff,.txt', hidden: true, onchange: () => take([...inp.files]) });
  const box = h('button.drop', { type: 'button', style: 'background:none;width:100%', onclick: () => inp.click(),
    ondragover: e => { e.preventDefault(); box.classList.add('over'); }, ondragleave: () => box.classList.remove('over'),
    ondrop: async e => { e.preventDefault(); box.classList.remove('over'); take(await filesFrom(e.dataTransfer)); } },
    icon('up'), h('strong', {}, 'Drop photos or a folder here, or choose files'), say);
  return h('div', {}, box, inp);
}

/** Preset, node and option controls. Returns [element, read]. */
async function optionFields(current) {
  const [presets, nodes] = await Promise.all([api('presets'), api('processingnodes')]);
  const node = h('select', { name: 'node' }, h('option', { value: '' }, 'First available'), nodes.map(n => h('option', { value: n.id, disabled: !n.online }, n.label + (n.online ? '' : ' (offline)'))));
  const box = h('div.opts');
  const now = new Map((current || []).map(o => [o.name, String(o.value)]));
  const avail = () => (nodes.find(n => String(n.id) === node.value) || nodes.find(n => n.local) || nodes[0])?.available_options || [];
  const read = () => [...box.querySelectorAll('[data-opt]')].map(e => ({ name: e.dataset.opt, value: e.type === 'checkbox' ? e.checked : e.value.trim(), def: e.dataset.def }))
    .filter(o => String(o.value) !== o.def && o.value !== '').map(({ name, value }) => ({ name, value }));
  const draw = () => {
    box.replaceChildren(...avail().map(o => {
      const def = String(o.value ?? ''), v = now.get(o.name) ?? def, d = { 'data-opt': o.name, 'data-def': o.type === 'bool' ? String(def === 'true') : def };
      const nice = o.name[0].toUpperCase() + o.name.slice(1).replaceAll('-', ' ');
      if (o.type === 'bool') return h('label.c', { title: o.help }, h('input', { type: 'checkbox', checked: v === 'true', ...d }), h('span', {}, nice, h('br'), h('small.soft', {}, o.help)));
      const list = Array.isArray(o.domain) && o.domain;
      const c = list ? h('select', d, list.map(x => h('option', { value: x }, x))) : h('input', { inputmode: ['int', 'float'].includes(o.type) ? 'decimal' : 'text', ...d });
      c.value = v;
      return h('label.f', {}, nice, c, h('small', {}, o.help));
    }));
  };
  const preset = h('select', { onchange: () => { const p = presets.find(p => String(p.id) === preset.value); if (p) { now.clear(); p.options.forEach(o => now.set(o.name, String(o.value))); draw(); } } },
    current && h('option', { value: '' }, 'As before'), presets.map(p => h('option', { value: p.id }, p.name)));
  node.onchange = () => { read().forEach(o => now.set(o.name, String(o.value))); draw(); };
  draw(); if (!current) preset.onchange?.(), preset.dispatchEvent(new Event('change'));
  const el = h('div.stack', {}, h('label.f', {}, 'Preset', preset), h('details', {}, h('summary', {}, 'All options'),
    nodes.length > 1 && h('label.f', { style: 'margin-top:8px' }, 'Process on', node), box,
    h('button.btn', { type: 'button', style: 'margin-top:12px', onclick: () => formBox('Save as preset', [field('Name', 'name', { required: true })], 'Save preset', async f => { await api('presets', { name: f.get('name'), options: read() }); toast('Preset saved'); }) }, 'Save these options as a preset')));
  return [el, () => ({ options: read(), processing_node: node.value ? +node.value : null })];
}

async function newMap(pid) {
  const [opts, read] = await optionFields();
  let files = [], n = 0;
  await modal('New map', close => {
    const err = h('p.err', { role: 'alert', hidden: true }), name = field('Name', 'name', { placeholder: `Map of ${day(Date.now())}`, maxlength: 200 });
    const b = h('button.btn.go', { disabled: true }, 'Upload and process');
    const f = h('form.stack', { onsubmit: async e => {
      e.preventDefault(); b.disabled = true;
      try {
        const t = await api(`projects/${pid}/tasks`, { name: name.querySelector('input').value || `Map of ${day(Date.now())}`, partial: true, ...read() });
        upload(pid, t.id, files); close(true); go(`/project/${pid}`, true);
      } catch (x) { err.textContent = x.message; err.hidden = false; b.disabled = false; }
    } }, picker((l, c) => { files = l; n = c; b.disabled = n < 3; err.hidden = n >= 3; err.textContent = 'At least 3 overlapping photos are needed.'; }), name, opts, err, h('footer', {}, b));
    return f;
  });
}

const importMap = pid => formBox('Import a finished map', [
  h('p.soft', {}, 'Use an all.zip file downloaded from Skyloom, WebODM or OpenDroneMap.'),
  h('label.f', {}, 'File', h('input', { type: 'file', name: 'file', accept: '.zip', required: true })), field('Name', 'name', { maxlength: 200 })],
  'Import', async f => {
    const d = new FormData(); d.append('name', f.get('name')); d.append('file', f.get('file'));
    const r = await fetch(`/api/projects/${pid}/tasks/import`, { method: 'POST', body: d }), v = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(v.detail || 'The file could not be imported');
    go(`/project/${pid}`, true);
  });

// Projects

const STATE = { 10: 'Waiting', 20: 'Processing', 30: 'Failed', 40: 'Done', 50: 'Canceled' };

async function home(page, pid) {
  let projects = await api('projects');
  if (pid && !projects.some(p => p.id === pid)) throw Object.assign(new Error('It may have been deleted.'), { status: 404 });
  const cur = projects.find(p => p.id === (pid ?? +localStorage.project)) || projects[0];
  if (cur) localStorage.project = cur.id;
  const list = h('ul.maps'), edit = cur?.permissions.includes('change');
  const nav = h('nav', { 'aria-label': 'Projects' }, projects.map(p => h('a.p', { href: `/project/${p.id}`, 'aria-current': p === cur && 'page' }, h('span', {}, p.name), h('span.num.soft', {}, p.tasks.length))));
  const addProject = () => formBox('New project', [field('Name', 'name', { required: true, maxlength: 200 }), field('Description', 'description')], 'Create project',
    async f => { const p = await api('projects', Object.fromEntries(f)); go(`/project/${p.id}`); });
  const side = h('aside.side', {}, h('div.head', {}, h('h2', {}, 'Projects'), h('button.btn.bare.icon', { 'aria-label': 'New project', onclick: addProject }, icon('plus'))), nav);
  const main = h('main.main', {}, cur ? [h('header', {}, h('div', {}, h('h1', {}, cur.name), cur.description && h('p.soft', {}, cur.description), !cur.owned && h('p.small.soft', {}, `Shared by ${cur.owner}`)),
    edit && h('div.row', {}, h('button.btn.go', { onclick: guard(() => newMap(cur.id)) }, icon('plus'), 'New map'),
      menu('Project actions', [['Import a map', () => importMap(cur.id)], ['Rename', () => formBox('Rename project', [field('Name', 'name', { value: cur.name, required: true }), field('Description', 'description', { value: cur.description })], 'Save', async f => { await api(`projects/${cur.id}`, Object.fromEntries(f), 'PATCH'); route(); })],
        cur.owned && ['Share with people', () => shareProject(cur)],
        cur.owned && ['Delete project', guard(async () => { if (await confirmBox('Delete this project?', `"${cur.name}" and ${count(cur.tasks.length, 'map')} in it will be deleted, with all photos and results. This cannot be undone.`, 'Delete project')) { await api(`projects/${cur.id}`, undefined, 'DELETE'); go('/', true); } }), '.bad']]))), list]
    : h('div.empty', {}, h('h2', {}, 'Create a project to hold your maps'), h('button.btn.go', { onclick: addProject }, 'New project')));
  if (!page(cur?.name, header(), h('div.home', {}, side, main)) || !cur) return;

  let last = '', timer, dead = false;
  const tick = async () => {
    clearTimeout(timer);
    let ts = [];
    try {
      ts = await api(`projects/${cur.id}/tasks`);
      if (dead) return;
      const key = JSON.stringify([ts, [...uploads].map(([k, u]) => [k, u.sent, u.done, u.failed])]);
      if (key !== last && !list.querySelector('.menu>div:not([hidden])')) { last = key; draw(ts); }
    } catch (e) { if (e.status === 401 || e.status === 404) return route(); }
    if (!dead) timer = setTimeout(tick, ts.some(t => t.status === 10 || t.status === 20 || uploads.has(t.id)) ? 1000 : 6000);
  };
  const draw = ts => {
    if (!ts.length) return list.replaceChildren(h('li.empty', {}, h('h2', {}, 'No maps yet'), h('p.soft', {}, 'Add overlapping drone photos and Skyloom makes a map, elevation models and a 3D model.'), edit && h('button.btn.go', { onclick: guard(() => newMap(cur.id)) }, 'New map')));
    // Keep keyboard focus where it was.
    const at = document.activeElement?.closest?.('li')?.dataset.id, which = document.activeElement?.className;
    list.replaceChildren(...ts.map(t => row(cur, t, edit, tick)));
    if (at) list.querySelector(`li[data-id="${at}"]`)?.querySelector(which ? '.' + which.split(' ').join('.') : 'a')?.focus();
  };
  tick();
  return () => { dead = true; clearTimeout(timer); };
}

function row(p, t, edit, refresh) {
  const url = `/map/${p.id}/${t.id}`, base = `projects/${p.id}/tasks/${t.id}`, u = uploads.get(t.id), s = t.statistics || {};
  const done = t.status === 40, busy = t.status === 10 || t.status === 20;
  const act = (path, body, m) => guard(async () => { await api(base + path, body, m); refresh(); });
  const parts = [];
  if (u && !u.failed) parts.push(h('div.facts', {}, h('span.state.run', {}, 'Uploading'), h('span.num', {}, `${num(u.done)} of ${count(u.count, 'file')}`), h('span.num', {}, `${bytes(u.sent)} of ${bytes(u.total)}`)), h('div.bar', {}, h('i', { style: `width:${100 * u.sent / u.total}%` })));
  else if (t.partial) parts.push(h('div.facts', {}, h('span.state.fail', {}, 'Upload not finished'), u && h('span', {}, u.failed)), edit && h('button.btn', { style: 'margin-top:8px', onclick: () => resume(p, t) }, 'Continue the upload'));
  else if (busy) parts.push(h('div.facts', {}, h('span.state.run', {}, STATE[t.status]), t.status === 20 && h('span.num', {}, `${num(100 * t.running_progress)}%`), t.status === 20 && h('span.num', {}, clock(t.processing_time)), h('span.num', {}, count(t.images_count, 'photo'))),
    t.status === 20 && h('div.bar', { role: 'progressbar', 'aria-valuenow': Math.round(100 * t.running_progress), 'aria-label': 'Processing' }, h('i', { style: `width:${100 * t.running_progress}%` })));
  else if (done) parts.push(h('div.facts.num', {}, s.area > 0 && h('span', {}, areaText(s.area)), t.images_count > 0 && h('span', {}, s.photos_placed && s.photos_placed < s.photos_total ? `${num(s.photos_placed)} of ${count(s.photos_total, 'photo')} used` : count(t.images_count, 'photo')),
    s.gsd > 0 && h('span', {}, `${num(s.gsd, 1)} cm detail`), t.images_count > 0 && t.processing_time > 0 && h('span', {}, `made in ${clock(t.processing_time)}`), h('span', {}, day(t.created_at)), t.public && h('span', {}, 'Shared by link')));
  else parts.push(h('div.facts', {}, h('span.state.fail', {}, STATE[t.status] || 'Not started'), h('span', {}, count(t.images_count, 'photo'))), t.last_error && h('p.small', {}, t.last_error));
  return h('li.map', { 'data-id': t.id },
    h('div.pic', {}, done ? h('img', { src: `/api/${base}/thumbnail?size=280`, alt: '', loading: 'lazy' }) : null, !done && icon(t.status === 30 ? 'close' : 'map')),
    h('div', {}, h('h3', {}, done ? h('a', { href: url }, t.name) : t.name), parts),
    h('div.row', { style: 'flex-wrap:nowrap' }, done && h('a.btn.open', { href: url }, 'Open map'),
      busy && edit && h('button.btn', { onclick: act('/cancel', {}) }, 'Cancel'),
      menu(`Actions for ${t.name}`, [!t.partial && ['Processing log', () => showLog(base, busy)], done && ['Download everything', `/api/${base}/download/all.zip`],
        edit && ['Rename', () => formBox('Rename map', [field('Name', 'name', { value: t.name, required: true })], 'Save', async f => { await api(base, { name: f.get('name') }, 'PATCH'); refresh(); })],
        edit && !busy && !t.partial && t.images_count > 0 && ['Process again', guard(() => again(base, t, refresh))],
        edit && ['Delete map', guard(async () => { if (await confirmBox('Delete this map?', `"${t.name}" will be deleted with its photos and results. This cannot be undone.`, 'Delete map')) { const x = uploads.get(t.id); if (x) x.stop = true; uploads.delete(t.id); await api(base + '/remove', {}); refresh(); } }), '.bad']])));
}

async function again(base, t, refresh) {
  const [el, read] = await optionFields(t.options || []);
  await formBox('Process again', [h('p.soft', {}, 'The new results replace the current ones when processing succeeds.'), el], 'Process', async () => {
    const r = read(); await api(base, { processing_node: r.processing_node }, 'PATCH'); await api(base + '/restart', { options: r.options }); refresh();
  });
}

function resume(p, t) {
  let files = [];
  return formBox('Continue the upload', [h('p.soft', {}, 'Choose the same photos again. Those already on the server are skipped.'), picker(l => { files = l; })], 'Continue', async () => {
    const have = new Set(await api(`projects/${p.id}/tasks/${t.id}/images`));
    upload(p.id, t.id, files.filter(f => !have.has(f.name)));
  });
}

function showLog(base, live) {
  let timer, line = 0;
  const pre = h('pre.log', { tabindex: 0 }, '');
  const pull = async () => {
    try { const l = await api(`${base}/output?f=json&line=${line}`); const end = pre.scrollTop + pre.clientHeight > pre.scrollHeight - 30; line += l.length; if (l.length) pre.append(l.join('\n') + '\n'); if (end) pre.scrollTop = pre.scrollHeight; } catch { }
    if (!pre.textContent) pre.textContent = 'Nothing has been logged yet.\n';
    if (live && pre.isConnected) timer = setTimeout(pull, 1500);
  };
  modal('Processing log', () => (setTimeout(pull), pre)).then(() => clearTimeout(timer));
}

async function shareProject(p) {
  const list = h('div.list');
  const draw = v => list.replaceChildren(...(v.length ? v.map(s => h('div', {}, h('div', {}, s.username), h('span.soft', {}, s.can_edit ? 'Can edit' : 'Can view'), h('button.btn', { onclick: guard(async () => draw(await api(`projects/${p.id}/shares`, { user: s.id, remove: true }))) }, 'Remove'))) : [h('p.soft', { style: 'padding:10px 0' }, 'Only you can see this project.')]));
  const [v, people] = await Promise.all([api(`projects/${p.id}/shares`), api('users')]); draw(v);
  const who = people.filter(u => u.username !== p.owner);
  await modal('Share with people', () => h('div.stack', {}, list, who.length ? h('form.row', { onsubmit: guard(async e => { e.preventDefault(); const f = new FormData(e.target); draw(await api(`projects/${p.id}/shares`, { user: f.get('user'), can_edit: f.get('edit') === '1' })); }) },
    h('select.grow', { name: 'user', 'aria-label': 'Person' }, who.map(u => h('option', { value: u.id }, u.username))), h('select.grow', { name: 'edit', 'aria-label': 'Access' }, h('option', { value: '0' }, 'Can view'), h('option', { value: '1' }, 'Can edit')), h('button.btn.go', {}, 'Share'))
    : h('p', {}, 'There is nobody else on this server yet. An administrator can add people in Settings.')));
}

// Settings

async function settings(page) {
  const me = ctx.me, [nodes, presets, users] = await Promise.all([api('processingnodes'), api('presets'), me.is_superuser ? api('admin/users') : []]);
  const again = guard(async f => { await f(); route(); });
  page('Settings', header({ href: '/', text: 'Settings' }), h('main.settings', {},
    h('section', {}, h('h2', {}, 'Your account'), h('p.soft', {}, `Signed in as ${me.username}`), h('div', {}, h('button.btn', { onclick: () => formBox('Change password', [
      field('Current password', 'current', { type: 'password', autocomplete: 'current-password', required: true }), field('New password', 'password', { type: 'password', autocomplete: 'new-password', required: true }, 'At least 8 characters. Other devices will be signed out.')], 'Change password',
      async f => { await api('me/password', Object.fromEntries(f)); toast('Password changed'); }) }, 'Change password'))),
    h('section', {}, h('h2', {}, 'Presets'), h('div.list', {}, presets.map(p => h('div', {}, h('div', {}, h('strong', {}, p.name), h('div.small.soft', {}, p.options.map(o => `${o.name}: ${o.value}`).join(', ') || 'Default options')),
      !p.system && h('button.btn', { onclick: () => again(() => api(`presets/${p.id}`, undefined, 'DELETE')) }, 'Delete'))))),
    h('section', {}, h('h2', {}, 'Processing'), h('p.soft', {}, 'Maps are made on this computer. You can also connect NodeODM servers and choose them for each map.'),
      h('div.list', {}, nodes.map(n => h('div', {}, h('div', {}, h('span.dot' + (n.online ? '' : '.off')), h('strong', {}, n.label), h('div.small.soft', {}, n.local ? 'Built in' : `${n.hostname}:${n.port}, ${n.online ? `${n.engine || 'odm'} ${n.engine_version || ''}` : 'offline'}`)),
        me.is_superuser && !n.local && h('button.btn', { onclick: () => again(() => api(`processingnodes/${n.id}`, undefined, 'DELETE')) }, 'Remove')))),
      me.is_superuser && h('div', {}, h('button.btn', { onclick: () => formBox('Connect a NodeODM server', [field('Host', 'hostname', { required: true, placeholder: '192.168.1.20' }), field('Port', 'port', { value: '3000', inputmode: 'numeric' }), field('Token', 'token', {}, 'Leave empty if the server has none.'), field('Label', 'label')], 'Connect',
        async f => { await api('processingnodes', Object.fromEntries(f)); setTimeout(route); }) }, 'Connect a NodeODM server'))),
    me.is_superuser && h('section', {}, h('h2', {}, 'People'), h('div.list', {}, users.map(u => h('div', {}, h('div', {}, h('strong', {}, u.username), h('div.small.soft', {}, u.is_superuser ? 'Administrator' : 'Member')),
      h('button.btn', { onclick: () => formBox(`Edit ${u.username}`, [field('New password', 'password', { type: 'password', autocomplete: 'new-password' }, 'Leave empty to keep the current one.'), h('label.c', {}, h('input', { type: 'checkbox', name: 'admin', checked: u.is_superuser }), 'Administrator')], 'Save',
        async f => { await api(`admin/users/${u.id}`, { password: f.get('password'), is_superuser: !!f.get('admin') }); setTimeout(route); }) }, 'Edit'),
      u.id !== me.id && h('button.btn.bad', { onclick: guard(async () => { if (await confirmBox('Delete this account?', `${u.username} will no longer be able to sign in.`, 'Delete account')) again(() => api(`admin/users/${u.id}`, undefined, 'DELETE')); }) }, 'Delete')))),
      h('div', {}, h('button.btn', { onclick: () => formBox('Add a person', [field('Username', 'username', { required: true, autocapitalize: 'none' }), field('Password', 'password', { type: 'password', required: true, autocomplete: 'new-password' }, 'At least 8 characters.'), h('label.c', {}, h('input', { type: 'checkbox', name: 'is_superuser' }), 'Administrator')], 'Add person',
        async f => { await api('admin/users', { ...Object.fromEntries(f), is_superuser: !!f.get('is_superuser') }); setTimeout(route); }) }, 'Add a person'))),
    h('p.small.soft', {}, `Skyloom ${me.version}`)));
}

route();

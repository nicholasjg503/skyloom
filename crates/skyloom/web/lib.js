// Small helpers shared by every page.
export function h(tag, props, ...kids) {
  const [name, ...cls] = tag.split('.');
  const e = document.createElement(name);
  if (cls.length) e.className = cls.join(' ');
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k in e && !['list', 'form', 'type', 'role'].includes(k) && typeof v !== 'string') e[k] = v;
    else if (k === 'value') e.value = v;
    else e.setAttribute(k, v === true ? '' : v);
  }
  e.append(...kids.flat(9).filter(k => k != null && k !== false));
  return e;
}

const ICONS = {
  plus: 'M12 5v14M5 12h14', more: 'M5 12h.01M12 12h.01M19 12h.01', close: 'M6 6l12 12M18 6L6 18', back: 'M15 5l-7 7 7 7',
  gear: 'M4 7h9M17 7h3M4 17h3M11 17h9M15 4.5v5M9 14.5v5', out: 'M14 4h5v16h-5M4 12h10M10 8l4 4-4 4', up: 'M12 16V5M7 10l5-5 5 5M5 20h14',
  down: 'M12 4v11M7 10l5 5 5-5M5 20h14', share: 'M8 12h8M9 7H7a5 5 0 000 10h2M15 7h2a5 5 0 010 10h-2', line: 'M5 19L19 5M4 15l5 5M15 4l5 5', area: 'M5 7l9-3 6 8-5 8-10-3z',
  volume: 'M3 18l5-9 4 5 3-4 6 8zM3 21h18', profile: 'M3 17c3 0 4-9 7-9s3 6 6 6 3-4 5-4M3 21h18', contour: 'M12 4c5 0 8 3 8 8s-4 8-8 8-8-3-8-8 3-8 8-8zM12 9c2 0 3 1 3 3s-1 3-3 3-3-1-3-3 1-3 3-3z',
  map: 'M4 6l5-2 6 2 5-2v14l-5 2-6-2-5 2zM9 4v14M15 6v14', cam: 'M4 8h4l1.5-2h5L16 8h4v11H4zM12 10.5a3 3 0 100 6 3 3 0 000-6z',
};
export function icon(n) {
  const s = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  s.setAttribute('viewBox', '0 0 24 24'); s.setAttribute('class', 'i'); s.setAttribute('aria-hidden', 'true');
  const p = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  p.setAttribute('d', ICONS[n]); s.append(p);
  if (n === 'more') s.style.strokeWidth = 3;
  return s;
}

export class ApiError extends Error { constructor(m, status) { super(m); this.status = status; } }
export async function api(path, body, method) {
  let r;
  try {
    r = await fetch('/api/' + path, {
      method: method || (body === undefined ? 'GET' : 'POST'),
      headers: body === undefined ? {} : { 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch { throw new ApiError('The server cannot be reached. Check your connection.', 0); }
  const text = await r.text();
  let v = null;
  try { v = text ? JSON.parse(text) : null; } catch { v = null; }
  if (!r.ok) throw new ApiError(v?.detail || `The server answered with an error (${r.status})`, r.status);
  return v;
}

export function toast(msg, bad) {
  const e = h(bad ? 'div.bad' : 'div', {}, msg);
  document.getElementById('toasts').append(e);
  setTimeout(() => e.remove(), bad ? 8000 : 3500);
}
export const guard = f => async (...a) => { try { return await f(...a); } catch (e) { toast(e.message, true); } };

/** Opens a modal. `build(close)` returns its content. Resolves with the value passed to close. */
export function modal(title, build) {
  return new Promise(done => {
    let v;
    const d = h('dialog', { 'aria-label': title, onclose: () => { d.remove(); done(v); } });
    const close = x => { v = x; d.close(); };
    d.append(h('div', {}, h('header', {}, h('h2', {}, title), h('button.btn.bare.icon', { type: 'button', 'aria-label': 'Close', onclick: () => close() }, icon('close'))), build(close)));
    document.body.append(d); d.showModal();
  });
}
export const confirmBox = (title, text, yes) => modal(title, close => h('div.stack', {}, h('p', {}, text),
  h('footer', {}, h('button.btn', { type: 'button', onclick: () => close(false) }, 'Keep it'), h('button.btn.bad', { type: 'button', onclick: () => close(true) }, yes))));

/** A form in a modal; `save` may throw to show an error. */
export const formBox = (title, fields, label, save) => modal(title, close => {
  const err = h('p.err', { role: 'alert', hidden: true });
  const f = h('form.stack', { onsubmit: async e => {
    e.preventDefault(); const b = f.querySelector('.go'); b.disabled = true; err.hidden = true;
    try { close(await save(new FormData(f)) ?? true); } catch (x) { err.textContent = x.message; err.hidden = false; } finally { b.disabled = false; }
  } }, fields, err, h('footer', {}, h('button.btn', { type: 'button', onclick: () => close() }, 'Cancel'), h('button.btn.go', {}, label)));
  return f;
});
export const field = (label, name, props, help) => h('label.f', {}, label, h('input', { name, ...props }), help && h('small', {}, help));

export function menu(label, items) {
  const box = h('div', { hidden: true });
  const b = h('button.btn.bare.icon', { type: 'button', 'aria-label': label, 'aria-expanded': 'false', onclick: e => { e.stopPropagation(); show(box.hidden); } }, icon('more'));
  const show = on => { box.hidden = !on; b.setAttribute('aria-expanded', on); if (on) box.querySelector('button,a')?.focus(); };
  box.append(...items.filter(Boolean).map(([t, f, cls]) => typeof f === 'string' ? h('a.btn', { href: f, download: true, onclick: () => show(false) }, t)
    : h('button.btn' + (cls || ''), { type: 'button', onclick: () => { show(false); f(); } }, t)));
  const w = h('div.menu', { onkeydown: e => { if (e.key === 'Escape') { show(false); b.focus(); } }, onfocusout: e => { if (!w.contains(e.relatedTarget)) show(false); } }, b, box);
  return w;
}

const nf = (d, o) => new Intl.NumberFormat(undefined, { maximumFractionDigits: d, ...o });
export const num = (v, d = 0) => v == null || !isFinite(v) ? '–' : nf(d).format(v);
export const sized = v => v == null ? '–' : Math.abs(v) >= 100 ? num(v, 0) : Math.abs(v) >= 10 ? num(v, 1) : num(v, 2);
export const metres = m => m >= 1000 ? `${num(m / 1000, 3)} km` : `${sized(m)} m`;
export const areaText = a => a == null ? '–' : a >= 1e6 ? `${num(a / 1e6, 2)} km²` : a >= 10000 ? `${num(a / 1e4, 2)} ha` : `${sized(a)} m²`;
export const bytes = b => b >= 1e9 ? `${num(b / 1e9, 2)} GB` : b >= 1e6 ? `${num(b / 1e6, 0)} MB` : `${num(b / 1e3, 0)} KB`;
export const clock = ms => { const s = Math.max(0, Math.round(ms / 1000)), m = Math.floor(s / 60), k = Math.floor(m / 60); return k ? `${k} h ${m % 60} min` : m ? `${m} min ${s % 60} s` : `${s} s`; };
export const day = s => new Date(s).toLocaleDateString(undefined, { day: 'numeric', month: 'short', year: 'numeric' });
export const count = (n, one, many = one + 's') => `${num(n)} ${n === 1 ? one : many}`;

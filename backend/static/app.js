import { el, button, chip, badge, scopeSwitcher, listRow, emptyState, loading, errorState, toast, confirmDialog } from './kit.js';

let csrf = '';
export async function api(path, options = {}) {
  const o = { credentials: 'same-origin', method: 'GET', ...options, headers: { ...(options.headers || {}) } };
  if (o.method !== 'GET') o.headers['X-CSRF'] = csrf;
  if (o.body && !(o.body instanceof FormData) && typeof o.body === 'object') {
    o.body = JSON.stringify(o.body); o.headers['Content-Type'] = 'application/json';
  }
  const r = await fetch(path, o);
  let data = null;
  try { data = await r.json(); } catch { /* empty body */ }
  if (!r.ok) {
    const d = data && data.detail;
    throw new Error(typeof d === 'string' ? d : r.status === 401 ? 'Please sign in.' : r.status === 403 ? 'Not allowed.' : `Request failed (${r.status})`);
  }
  return data;
}

const S = { me: { user: null }, cat: null, campus: null, building: null, floor: null, room: null, day: null, sched: null, slot: null, dur: null, busy: false };
const root = document.getElementById('main');
const isManage = () => location.pathname.replace(/\/$/, '').endsWith('/manage');
const campusOf = () => S.cat.campuses.find(c => c.id === S.campus);
const tz = () => campusOf()?.timezone || 'UTC';
const dayIn = (ms, z) => new Intl.DateTimeFormat('en-CA', { timeZone: z, year: 'numeric', month: '2-digit', day: '2-digit' }).format(ms);
const hm = (s) => new Intl.DateTimeFormat('en-GB', { timeZone: tz(), hour: '2-digit', minute: '2-digit', hour12: false }).format(s * 1000);
const addDay = (d, n) => { const t = new Date(d + 'T00:00:00Z'); t.setUTCDate(t.getUTCDate() + n); return t.toISOString().slice(0, 10); };
const dayLabel = d => new Intl.DateTimeFormat('en-GB', { timeZone: 'UTC', weekday: 'long', day: 'numeric', month: 'long' }).format(new Date(d + 'T00:00:00Z'));

async function loadCatalog() {
  const [me, cat] = await Promise.all([api('/site/me'), api('/site/catalog')]);
  csrf = me.csrf || ''; S.me = me; S.cat = cat;
  if (!cat.campuses.some(c => c.id === S.campus)) S.campus = cat.campuses[0]?.id ?? null;
  fixScope();
}
function fixScope() {
  const c = S.cat;
  const bs = c.buildings.filter(b => b.campus === S.campus);
  if (!bs.some(b => b.id === S.building)) S.building = bs[0]?.id ?? null;
  const fs = c.floors.filter(f => f.building_id === S.building);
  if (!fs.some(f => f.id === S.floor)) S.floor = fs[0]?.id ?? null;
  if (!roomsInCampus().some(r => r.id === S.room)) S.room = null;
  if (!S.day || S.dayCampus !== S.campus) { S.day = dayIn(Date.now(), tz()); S.dayCampus = S.campus; }
}
const roomsInCampus = () => S.cat.rooms.filter(r => r.campus === S.campus);

function renderHeader() {
  const nav = document.getElementById('nav'); nav.replaceChildren();
  const who = document.getElementById('who'); who.replaceChildren();
  const u = S.me.user;
  if (u?.admin) nav.append(el('a', { href: '/manage', 'data-link': '', class: isManage() ? 'on' : '' }, 'Manage'));
  if (isManage()) nav.prepend(el('a', { href: '/', 'data-link': '' }, 'Rooms'));
  if (u) who.append(el('span', { class: 'nick', text: u.nickname }), button('Sign out', async () => {
    try { await api('/site/logout', { method: 'POST' }); } catch (e) { toast(e.message, 'danger'); }
    await boot();
  }));
  else who.append(el('a', { class: 'btn primary', href: '/site/login' }, 'Sign in with 21ID'));
}

async function render() {
  renderHeader();
  if (isManage()) return renderManage();
  root.replaceChildren(loading());
  const view = el('div', { class: 'wrap' });
  if (!S.cat.campuses.length) {
    root.replaceChildren(el('div', { class: 'wrap' }, emptyState({
      title: S.me.user?.admin ? 'No campuses yet' : 'Room booking is not set up yet',
      body: S.me.user?.admin ? 'Add your campus, building, floor plan and rooms to open bookings.' : 'No campus has published rooms. Check back soon.',
      action: S.me.user?.admin ? el('a', { class: 'btn primary', href: '/manage', 'data-link': '' }, 'Set up campus') : null })));
    return;
  }
  const camps = S.cat.campuses.map(c => ({ value: c.id, label: c.name }));
  const blds = S.cat.buildings.filter(b => b.campus === S.campus).map(b => ({ value: b.id, label: b.name }));
  const flrs = S.cat.floors.filter(f => f.building_id === S.building).map(f => ({ value: f.id, label: f.name }));
  view.append(el('div', { class: 'scopes' },
    scopeSwitcher('Campus', camps, S.campus, v => { S.campus = v; S.room = null; fixScope(); render(); }),
    scopeSwitcher('Building', blds, S.building, v => { S.building = +v; S.floor = null; S.room = null; fixScope(); render(); }),
    scopeSwitcher('Floor', flrs, S.floor, v => { S.floor = +v; render(); })));
  const rooms = roomsInCampus();
  if (!rooms.length) {
    view.append(emptyState({ title: 'No rooms on this campus', body: 'Rooms appear here once the campus admin adds them.' }));
    root.replaceChildren(view); return;
  }
  const grid = el('div', { class: 'grid' }, mapPanel(), roomPanel());
  view.append(grid);
  root.replaceChildren(view);
  if (S.room) loadSchedule();
}

function mapPanel() {
  const floor = S.cat.floors.find(f => f.id === S.floor);
  const onFloor = S.cat.rooms.filter(r => r.floor_id === S.floor && r.box);
  const p = el('section', { class: 'map-panel', 'aria-label': 'Floor plan' });
  if (!floor) return p.append(emptyState({ title: 'No floor plan', body: 'Pick a room from the list.' })), p;
  const canvas = el('div', { class: 'canvas' }, el('img', { src: floor.image_url, alt: `Plan of ${floor.name}`, draggable: 'false' }));
  for (const r of onFloor) {
    const [x, y, w, h] = r.box;
    canvas.append(el('button', { type: 'button', class: 'hot', 'aria-pressed': String(r.id === S.room), 'aria-label': r.name,
      style: { left: x * 100 + '%', top: y * 100 + '%', width: w * 100 + '%', height: h * 100 + '%' }, onclick: () => pick(r.id) }, el('span', { text: r.name })));
  }
  p.append(canvas);
  if (!onFloor.length) p.append(el('p', { class: 'hint', text: 'No rooms are placed on this plan yet. Use the list.' }));
  return p;
}

function roomPanel() {
  const p = el('aside', { class: 'side' });
  const list = el('ul', { class: 'rooms', 'aria-label': 'Rooms' });
  const rs = roomsInCampus();
  const here = rs.filter(r => r.floor_id === S.floor), other = rs.filter(r => r.floor_id !== S.floor);
  for (const r of [...here, ...other]) list.append(listRow({ title: r.name, meta: [r.location, `${r.capacity} seats`].filter(Boolean).join(' · '), selected: r.id === S.room, onclick: () => pick(r.id) }));
  p.append(el('h2', { class: 'sec', text: 'Rooms' }), list, el('div', { class: 'book', id: 'book' }, S.room ? loading() : bookEmpty()));
  return p;
}
const bookEmpty = () => el('div', { class: 'book-empty' }, el('strong', { text: 'Select a room' }), el('span', { text: 'Tap a room on the plan or in the list to see free times.' }));
function pick(id) { S.room = id; S.slot = null; S.dur = null; const r = S.cat.rooms.find(x => x.id === id); if (r?.floor_id) { S.floor = r.floor_id; const f = S.cat.floors.find(x => x.id === r.floor_id); if (f) S.building = f.building_id; } render(); }

async function loadSchedule() {
  const box = document.getElementById('book'); if (!box) return;
  const room = S.cat.rooms.find(r => r.id === S.room), key = `${S.room}|${S.day}`;
  S.key = key;
  try {
    const d = await api(`/site/schedule?room_id=${S.room}&day=${S.day}`);
    if (S.key !== key) return;
    S.sched = d; box.replaceChildren(...bookingUI(room));
  } catch (e) { box.replaceChildren(errorState(e.message, loadSchedule)); }
}

function bookingUI(room) {
  const { slots, events } = S.sched, u = S.me.user;
  const today = dayIn(Date.now(), tz());
  const out = [el('div', { class: 'room-h' }, el('h2', { text: room.name }), el('span', { class: 'row-m', text: [room.location, `${room.capacity} seats`].filter(Boolean).join(' · ') }))];
  out.push(el('div', { class: 'daybar' },
    button('‹', () => { S.day = addDay(S.day, -1); S.slot = null; loadSchedule(); }, { aria: 'Previous day', disabled: S.day <= today }),
    el('label', { class: 'daypick' }, el('span', { class: 'sr', text: 'Day' }), el('input', { type: 'date', value: S.day, min: today, onchange: e => { if (e.target.value) { S.day = e.target.value; S.slot = null; loadSchedule(); } } }), el('span', { text: dayLabel(S.day) })),
    button('›', () => { S.day = addDay(S.day, 1); S.slot = null; loadSchedule(); }, { aria: 'Next day' })));
  out.push(el('h3', { class: 'sec', text: 'Available times' }));
  if (!slots.length) out.push(el('p', { class: 'hint', text: 'No free times this day. Try another date.' }));
  else out.push(el('div', { class: 'chips' }, slots.map(s => chip(hm(s.start), S.slot === s.start, () => { S.slot = s.start; S.dur = null; loadSchedule(); }))));
  const sl = slots.find(s => s.start === S.slot);
  if (sl) {
    if (!sl.durations.includes(S.dur)) S.dur = sl.durations[0];
    out.push(el('h3', { class: 'sec', text: 'Duration' }), el('div', { class: 'chips' }, sl.durations.map(m => chip(m >= 60 && m % 60 === 0 ? `${m / 60} h` : `${m} min`, S.dur === m, () => { S.dur = m; loadSchedule(); }))));
    out.push(u ? button(`Book ${hm(S.slot)}–${hm(S.slot + S.dur * 60)}`, book, { variant: 'primary', disabled: S.busy })
      : el('a', { class: 'btn primary', href: '/site/login' }, 'Sign in with 21ID to book'));
  } else S.slot = null;
  out.push(el('h3', { class: 'sec', text: 'Timetable' }));
  if (!events.length) out.push(el('p', { class: 'hint', text: 'Nothing booked this day.' }));
  else out.push(el('ul', { class: 'tt' }, events.map(ev => el('li', { class: ev.mine ? 'mine' : '' },
    el('span', { class: 'tt-t', text: `${hm(ev.start)}–${hm(ev.end)}` }),
    ev.mine ? badge('Yours', 'info') : badge('Booked', 'muted'),
    ev.mine ? button('Cancel', () => cancel(ev), { variant: 'ghost' }) : null))));
  return out;
}

async function book() {
  S.busy = true;
  try { await api('/site/bookings', { method: 'POST', body: { room_id: S.room, start: S.slot, duration: S.dur } }); toast('Room booked.', 'success'); S.slot = null; S.dur = null; }
  catch (e) { toast(e.message, 'danger'); }
  S.busy = false; loadSchedule();
}
async function cancel(ev) {
  if (!await confirmDialog({ title: 'Cancel booking?', body: `${hm(ev.start)}–${hm(ev.end)} will be freed for others.`, confirm: 'Cancel booking', danger: true })) return;
  try { await api(`/site/bookings/${ev.id}`, { method: 'DELETE' }); toast('Booking cancelled.', 'success'); } catch (e) { toast(e.message, 'danger'); }
  loadSchedule();
}

async function renderManage() {
  if (!S.me.user?.admin) {
    root.replaceChildren(el('div', { class: 'wrap' }, emptyState({ title: S.me.user ? 'Admins only' : 'Sign in required', body: S.me.user ? 'Your account cannot manage rooms.' : 'Sign in with 21ID to continue.',
      action: S.me.user ? el('a', { class: 'btn primary', href: '/', 'data-link': '' }, 'Back to rooms') : el('a', { class: 'btn primary', href: '/site/login' }, 'Sign in with 21ID') })));
    return;
  }
  root.replaceChildren(loading());
  try {
    const { mountAdmin } = await import('./admin.js');
    const host = el('div', { class: 'wrap admin' });
    root.replaceChildren(host);
    await mountAdmin(host, { catalog: S.cat, api, reload: async () => { await loadCatalog(); await render(); } });
  } catch (e) { root.replaceChildren(el('div', { class: 'wrap' }, errorState(e.message, renderManage))); }
}

document.addEventListener('click', e => {
  const a = e.target.closest('a[data-link]');
  if (!a || e.metaKey || e.ctrlKey || e.shiftKey || e.button) return;
  e.preventDefault(); history.pushState(null, '', a.getAttribute('href')); render();
});
addEventListener('popstate', render);

async function boot() {
  try { await loadCatalog(); await render(); }
  catch (e) { renderHeader(); root.replaceChildren(el('div', { class: 'wrap' }, errorState(e.message, boot))); }
}
boot();

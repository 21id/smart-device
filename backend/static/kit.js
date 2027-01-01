// Vanilla adaptations of components/components/kit (tactile-button, scope-switcher, list-row, badge-status, empty-state, confirm-dialog);
// tokens/geometry follow kit sources and gallery/styles.css. No kit calendar/time widget exists; day/time pickers stay native input + chips.
export function el(tag, props = {}, ...kids) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k === 'class') n.className = v;
    else if (k === 'text') n.textContent = v;
    else if (k.startsWith('on')) n.addEventListener(k.slice(2), v);
    else if (k === 'style' && typeof v === 'object') Object.assign(n.style, v);
    else n.setAttribute(k, v === true ? '' : v);
  }
  for (const c of kids.flat()) if (c != null && c !== false) n.append(c.nodeType ? c : document.createTextNode(c));
  return n;
}
export const button = (label, onclick, o = {}) =>
  el('button', { type: 'button', class: `btn ${o.variant || 'secondary'}`, onclick, disabled: o.disabled, 'aria-label': o.aria }, label);
export const chip = (label, selected, onclick, o = {}) =>
  el('button', { type: 'button', class: 'chip', 'aria-pressed': String(!!selected), onclick, disabled: o.disabled, title: o.title }, label);
export const badge = (text, tone = 'info') => el('span', { class: `badge ${tone}`, 'data-tone': tone, text });
export function scopeSwitcher(label, items, value, onChange) {
  if (!items.length) return null;
  if (items.length === 1) return el('div', { class: 'scope single' }, el('span', { class: 'scope-l', text: label }), el('strong', { text: items[0].label }));
  const sel = el('select', { 'aria-label': label, onchange: e => onChange(e.target.value) },
    items.map(i => el('option', { value: i.value, selected: String(i.value) === String(value) }, i.label)));
  return el('label', { class: 'scope' }, el('span', { class: 'scope-l', text: label }), sel);
}
export const listRow = ({ title, meta, selected, onclick, trailing }) =>
  el('li', {}, el('button', { type: 'button', class: 'row', 'aria-current': selected ? 'true' : null, onclick },
    el('span', { class: 'row-main' }, el('span', { class: 'row-t', text: title }), meta ? el('span', { class: 'row-m', text: meta }) : null), trailing));
export const emptyState = ({ title, body, action }) =>
  el('div', { class: 'empty' },
    el('div', { class: 'empty-art', 'aria-hidden': 'true' }),
    el('h2', { text: title }), body ? el('p', { text: body }) : null, action || null);
export const loading = (t = 'Loading…') => el('div', { class: 'boot', role: 'status' }, t);
export const errorState = (msg, retry) => emptyState({ title: 'Something went wrong', body: msg, action: retry && button('Try again', retry, { variant: 'primary' }) });
export function toast(msg, tone = 'info') {
  const t = el('div', { class: `toast ${tone}`, role: tone === 'danger' ? 'alert' : 'status', text: msg });
  document.getElementById('toasts').append(t);
  setTimeout(() => t.remove(), 4500);
}
export function confirmDialog({ title, body, confirm = 'Confirm', danger }) {
  return new Promise(res => {
    const d = el('dialog', { class: 'dlg' }, el('h2', { text: title }), el('p', { text: body }),
      el('div', { class: 'dlg-a' },
        button('Cancel', () => d.close('no')),
        button(confirm, () => d.close('yes'), { variant: danger ? 'danger' : 'primary' })));
    d.addEventListener('close', () => { res(d.returnValue === 'yes'); d.remove(); });
    document.body.append(d); d.showModal();
  });
}

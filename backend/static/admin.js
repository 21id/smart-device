const el = (tag, props = {}, ...kids) => {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k === "on") for (const [e, f] of Object.entries(v)) n.addEventListener(e, f);
    else if (k in n && k !== "list") n[k] = v;
    else n.setAttribute(k, v);
  }
  n.append(...kids.flat().filter((x) => x != null));
  return n;
};
const opts = (items, label, val = (x) => x.id, empty) => [
  ...(empty ? [el("option", { value: "" }, empty)] : []),
  ...items.map((x) => el("option", { value: String(val(x)) }, label(x))),
];
const clamp = (v) => Math.min(1, Math.max(0, v));
const r4 = (v) => Math.round(v * 10000) / 10000;

export function mountAdmin(root, { catalog, api, reload }) {
  if (!document.querySelector("link[data-admin-css]")) {
    document.head.append(el("link", { rel: "stylesheet", href: new URL("./admin.css", import.meta.url).href, "data-admin-css": "" }));
  }
  const wrap = el("div", { className: "adm" });
  root.replaceChildren(wrap);

  const msgBox = () => el("div", { className: "msg", role: "status", "aria-live": "polite" });
  const say = (m, text, err) => { m.textContent = text; m.className = "msg " + (err ? "err" : "ok"); };
  const run = async (m, fn, done) => {
    try { await fn(); say(m, "Saved"); if (done) await done(); }
    catch (e) { say(m, e?.message || String(e), true); }
  };
  const field = (label, input) => el("label", {}, label, input);
  const inp = (name, extra = {}) => el("input", { name, required: true, ...extra });
  const section = (title, ...kids) => el("section", {}, el("h2", {}, title), ...kids);
  const form = (fields, submitLabel, onSubmit) => {
    const m = msgBox();
    const f = el("form", { on: { submit: (e) => { e.preventDefault(); run(m, () => onSubmit(f), async () => { f.reset(); await reload(); }); } } },
      ...fields, el("button", { type: "submit" }, submitLabel));
    return [f, m];
  };
  const post = (path, body) => api(path, { method: "POST", body });
  const campusSel = (name) => el("select", { name, required: true }, ...opts(catalog.campuses, (c) => c.name, (c) => c.id, "Campus"));

  // Campuses, buildings, rooms
  const [cf, cm] = form([
    field("ID", inp("id", { pattern: "[a-z0-9_-]+", placeholder: "kzn" })),
    field("Name", inp("name")),
    field("Timezone", inp("timezone", { placeholder: "Europe/Moscow" })),
  ], "Add campus", (f) => post("/site/campuses", Object.fromEntries(new FormData(f))));
  const [bf, bm] = form([field("Campus", campusSel("campus")), field("Building", inp("name"))],
    "Add building", (f) => post("/site/buildings", Object.fromEntries(new FormData(f))));
  const [rf, rm] = form([
    field("Campus", campusSel("campus")), field("Room", inp("name")), field("Location", inp("location")),
    field("Capacity", inp("capacity", { type: "number", min: 1, value: 4 })),
  ], "Add room", (f) => { const d = Object.fromEntries(new FormData(f)); d.capacity = +d.capacity; return post("/site/rooms", d); });
  // Plan upload: one or many files, per-plan editable floor names
  const FLOOR_KEY = "adm.floor";
  const bSel = el("select", { required: true, "aria-label": "Building" },
    ...opts(catalog.buildings, (b) => `${catalog.campuses.find((c) => c.id === b.campus)?.name || b.campus} / ${b.name}`, (b) => b.id, "Building"));
  const picker = el("input", { type: "file", multiple: true, accept: "image/png,image/jpeg", "aria-label": "Plans (PNG/JPEG)" });
  const list = el("div", { className: "ups" });
  const upBtn = el("button", { type: "submit" }, "Upload plans");
  const um = msgBox();
  let items = [];
  const guess = (n) => n.replace(/\.[^.]+$/, "").replace(/[_-]+/g, " ").trim();
  const renderItems = () => {
    list.replaceChildren(...items.map((it) => {
      const name = el("input", { value: it.name, "aria-label": `Floor name for ${it.file.name}`, disabled: it.state === "busy" || it.state === "ok",
        on: { input: () => (it.name = name.value) } });
      const st = el("span", { className: "st " + it.state, title: it.error || "" },
        it.state === "busy" ? "Uploading…" : it.state === "ok" ? "Uploaded" : it.state === "err" ? it.error : "Ready");
      const rm = el("button", { type: "button", className: "sec", disabled: it.state === "busy", on: { click: () => { items = items.filter((x) => x !== it); renderItems(); } } }, "Remove");
      return el("div", { className: "up" }, el("span", { className: "fn" }, it.file.name), name, st, rm);
    }));
  };
  picker.addEventListener("change", () => {
    items = [...picker.files].map((file) => ({ file, name: guess(file.name), state: "ready", error: "" }));
    picker.value = ""; renderItems();
  });
  const uf = el("form", { on: { submit: (e) => {
    e.preventDefault();
    const todo = items.filter((it) => it.state !== "ok");
    if (!bSel.value) return say(um, "Choose a building", true);
    if (!todo.length) return say(um, "Choose plan files", true);
    if (todo.some((it) => !it.name.trim())) return say(um, "Every plan needs a floor name", true);
    upBtn.disabled = true;
    let done = 0, lastId = null;
    const prog = () => say(um, `Uploading ${done}/${todo.length}…`);
    prog();
    Promise.all(todo.map(async (it) => {
      it.state = "busy"; it.error = ""; renderItems();
      try {
        const fd = new FormData();
        fd.append("building_id", bSel.value); fd.append("name", it.name.trim()); fd.append("file", it.file);
        const r = await post("/site/floors", fd);
        it.state = "ok"; if (r?.id != null) lastId = r.id;
      } catch (err) { it.state = "err"; it.error = err?.message || String(err); }
      done++; prog(); renderItems();
    })).then(async () => {
      upBtn.disabled = false;
      const bad = todo.filter((it) => it.state === "err").length;
      say(um, bad ? `${todo.length - bad} uploaded, ${bad} failed — fix and retry` : "Saved", !!bad);
      if (lastId != null) sessionStorage.setItem(FLOOR_KEY, String(lastId));
      if (todo.length > bad) { const keep = items.filter((it) => it.state === "err"); await reload(); if (keep.length && um.isConnected) { items = keep; renderItems(); } }
    });
  } } }, field("Building", bSel), field("Plans (PNG/JPEG, several allowed)", picker), upBtn);
  const ff = el("div", { className: "upl" }, uf, list), fm = um;
  const structure = section("Campuses, buildings, rooms", cf, cm, bf, bm, rf, rm, ff, fm);

  // Box editor
  const roomSel = el("select", { "aria-label": "Room" }, ...opts(catalog.rooms, (r) => `${r.name} (${r.campus})`));
  const floorSel = el("select", { "aria-label": "Floor" }, ...opts(catalog.floors, (f) => {
    const b = catalog.buildings.find((x) => x.id === f.building_id);
    return `${b?.name || ""} ${f.name}`.trim();
  }, (f) => f.id, "No floor"));
  const num = (n) => el("input", { type: "number", min: 0, max: 1, step: 0.01, "aria-label": n, title: n, required: true });
  const nx = num("x"), ny = num("y"), nw = num("w"), nh = num("h");
  const nums = [nx, ny, nw, nh];
  const plan = el("div", { className: "plan", hidden: true });
  const em = msgBox();
  let box = null;

  const room = () => catalog.rooms.find((r) => r.id === +roomSel.value);
  const floor = () => catalog.floors.find((f) => f.id === +floorSel.value);
  const syncNums = () => nums.forEach((n, i) => (n.value = box ? String(box[i]) : ""));
  const draw = () => {
    plan.replaceChildren();
    const fl = floor();
    plan.hidden = !fl;
    if (!fl) return;
    plan.append(el("img", { src: fl.image_url, alt: `Plan ${fl.name}`, draggable: false }));
    for (const r of catalog.rooms) {
      if (r.id === +roomSel.value || r.floor_id !== fl.id || !r.box) continue;
      plan.append(rect(r.box, "bx", r.name));
    }
    if (box) plan.append(rect(box, "bx cur", "Selected room"));
  };
  const rect = (b, cls, title) => el("div", { className: cls, title, style: `left:${b[0] * 100}%;top:${b[1] * 100}%;width:${b[2] * 100}%;height:${b[3] * 100}%` });
  const loadRoom = () => {
    const r = room();
    floorSel.value = r?.floor_id ? String(r.floor_id) : "";
    box = r?.box ? [...r.box] : null;
    syncNums(); draw();
  };
  const fromNums = () => {
    const v = nums.map((n) => (n.value === "" ? NaN : clamp(+n.value)));
    if (v.some(Number.isNaN)) return;
    v[2] = Math.min(v[2], 1 - v[0]); v[3] = Math.min(v[3], 1 - v[1]);
    box = v.map(r4); draw();
  };
  nums.forEach((n) => n.addEventListener("change", fromNums));
  roomSel.addEventListener("change", loadRoom);
  floorSel.addEventListener("change", () => { if (!floorSel.value) box = null; syncNums(); draw(); });

  let start = null;
  const pt = (e) => {
    const b = plan.getBoundingClientRect();
    return [clamp((e.clientX - b.left) / b.width), clamp((e.clientY - b.top) / b.height)];
  };
  plan.addEventListener("pointerdown", (e) => {
    if (e.button) return;
    start = pt(e); plan.setPointerCapture(e.pointerId);
    box = [r4(start[0]), r4(start[1]), 0, 0]; syncNums(); draw();
  });
  plan.addEventListener("pointermove", (e) => {
    if (!start) return;
    const p = pt(e);
    box = [r4(Math.min(start[0], p[0])), r4(Math.min(start[1], p[1])), r4(Math.abs(p[0] - start[0])), r4(Math.abs(p[1] - start[1]))];
    syncNums(); draw();
  });
  const end = () => { if (start && box && (box[2] < 0.005 || box[3] < 0.005)) { box = room()?.box ? [...room().box] : null; syncNums(); draw(); } start = null; };
  plan.addEventListener("pointerup", end);
  plan.addEventListener("pointercancel", end);

  const save = el("button", { type: "button", on: { click: () => run(em, async () => {
    if (!room()) throw new Error("Choose a room");
    if (!box || !floorSel.value) throw new Error("Choose a floor and draw a box");
    await api(`/site/rooms/${room().id}/box`, { method: "PUT", body: { floor_id: +floorSel.value, box } });
  }, reload) } }, "Save box");
  const rem = el("button", { type: "button", className: "danger", on: { click: () => run(em, async () => {
    if (!room()) throw new Error("Choose a room");
    await api(`/site/rooms/${room().id}/box`, { method: "PUT", body: { floor_id: null, box: null } });
  }, reload) } }, "Remove box");
  const editor = section("Room position on plan",
    el("div", { className: "row" }, field("Room", roomSel), field("Floor", floorSel)),
    el("p", {}, "Drag on the plan to draw a new box (replaces the current one), or enter values 0–1."),
    plan,
    el("div", { className: "row" }, field("X", nx), field("Y", ny), field("Width", nw), field("Height", nh), save, rem),
    em);

  // Grants
  const grm = msgBox();
  const gRoom = el("select", { "aria-label": "Room" }, ...opts(catalog.rooms, (r) => r.name));
  const gList = el("ul", { "aria-label": "Granted users" });
  const gNick = inp("nickname", { autocomplete: "off" });
  const loadGrants = async () => {
    gList.replaceChildren();
    if (!gRoom.value) return;
    try {
      const d = await api(`/site/grants?room_id=${gRoom.value}`);
      for (const n of d.grants) gList.append(el("li", {}, n, el("button", { type: "button", className: "sec", "aria-label": `Remove ${n}`,
        on: { click: () => run(grm, () => post("/site/grants", { room_id: +gRoom.value, nickname: n, action: "remove" }), loadGrants) } }, "×")));
      if (!d.grants.length) gList.append(el("li", {}, "No grants"));
    } catch (e) { say(grm, e.message, true); }
  };
  gRoom.addEventListener("change", loadGrants);
  const gForm = el("form", { on: { submit: (e) => { e.preventDefault();
    run(grm, () => post("/site/grants", { room_id: +gRoom.value, nickname: gNick.value.trim(), action: "add" }), async () => { gNick.value = ""; await loadGrants(); }); } } },
    field("Room", gRoom), field("Verified nickname", gNick), el("button", { type: "submit" }, "Grant"));
  const grants = section("Room access", gForm, gList, grm);
  loadGrants();

  // Participants
  const pm = msgBox();
  const pRoom = el("select", { "aria-label": "Room" }, ...opts(catalog.rooms, (r) => r.name));
  const pDay = el("input", { type: "date", required: true, "aria-label": "Day", value: new Date().toLocaleDateString("sv") });
  const pEvent = el("select", { "aria-label": "Booking" });
  const pNick = inp("nickname", { autocomplete: "off" });
  const loadEvents = async () => {
    pEvent.replaceChildren();
    if (!pRoom.value || !pDay.value) return;
    const camp = catalog.campuses.find((c) => c.id === catalog.rooms.find((r) => r.id === +pRoom.value)?.campus);
    const fmt = new Intl.DateTimeFormat([], { hour: "2-digit", minute: "2-digit", timeZone: camp?.timezone });
    try {
      const d = await api(`/site/schedule?room_id=${pRoom.value}&day=${pDay.value}`);
      pEvent.append(...opts(d.events, (v) => `${fmt.format(v.start * 1000)}–${fmt.format(v.end * 1000)}`, (v) => v.id, d.events.length ? undefined : "No bookings"));
    } catch (e) { say(pm, e.message, true); }
  };
  pRoom.addEventListener("change", loadEvents); pDay.addEventListener("change", loadEvents);
  const act = (action) => () => run(pm, () => post("/site/participants", { event_id: +pEvent.value, nickname: pNick.value.trim(), action }), () => { pNick.value = ""; });
  const parts = section("Booking participants",
    el("form", { on: { submit: (e) => { e.preventDefault(); act("add")(); } } },
      field("Room", pRoom), field("Day", pDay), field("Booking", pEvent), field("Verified nickname", pNick),
      el("button", { type: "submit" }, "Add"),
      el("button", { type: "button", className: "danger", on: { click: () => pNick.value.trim() && pEvent.value && act("remove")() } }, "Remove")),
    pm);
  loadEvents();

  wrap.append(structure, editor, grants, parts);
  loadRoom();
  const pending = sessionStorage.getItem(FLOOR_KEY);
  if (pending) {
    sessionStorage.removeItem(FLOOR_KEY);
    if (catalog.floors.some((f) => f.id === +pending)) { floorSel.value = pending; box = null; syncNums(); draw(); }
  }
}

// A stand-in for 21ID on localhost, for screenshots of the host build. Booking views come from booking-app itself;
// the sign-in QR is made and converted the way web21/terminals.py does it. The token picks a scenario.
//   QR_PYTHON=<python with opencv and numpy> bun preview/server.ts
const app = `${import.meta.dir}/../../../booking-app`;
const { testDb, harness, seed, screenOf, ALICE, BOB, NOW } = await import(`${app}/test/helpers.ts`);
const { book } = await import(`${app}/src/rooms.ts`);

export const QR_VALUE = "https://app.21id.uz/terminal-login#Zk3v9QpL7mN2xR8sT4wY6bC1dF5gH0jKaE-uVi_oPqs";

// terminals.qr_image, then the resize and rgb565 packing of GET /images/{key}.
const QR_PY = `
import sys, cv2, numpy as np
from PIL import Image
matrix = cv2.QRCodeEncoder.create().encode(sys.argv[1])
matrix = np.pad(matrix, 4, constant_values=255)
scale = max(1, 320 // matrix.shape[0])
picture = Image.fromarray(np.repeat(np.repeat(matrix, scale, 0), scale, 1))
w = int(sys.argv[2])
if w < picture.width:
    picture = picture.resize((w, picture.height * w // picture.width), Image.NEAREST)
a = np.asarray(picture.convert("RGB"), dtype=np.uint16)
sys.stdout.buffer.write(((a[..., 0] >> 3) << 11 | (a[..., 1] >> 2) << 5 | a[..., 2] >> 3).astype("<u2").tobytes())
`;
function qr(width: number) {
  const run = Bun.spawnSync([process.env.QR_PYTHON ?? "python3", "-c", QR_PY, QR_VALUE, String(width)]);
  if (!run.success) throw new Error("QR_PYTHON needs opencv, numpy and pillow: " + run.stderr.toString());
  const side = Math.sqrt(run.stdout.length / 2);
  return new Response(run.stdout, { headers: { "X-Width": String(side), "X-Height": String(side) } });
}

const words = (v: string, more = {}) => ({ type: "TextBlock", text: v, wrap: true, ...more });
const act = (title: string, verb: string, style = "default", data?: object) => ({ type: "Action.Execute", title, verb, style, ...(data ? { data } : {}) });
const card = (body: object[], actions: object[] = []) => ({ type: "AdaptiveCard", version: "1.5", body, actions });
const tile = (n: string) => ({ type: "Column", width: "stretch", style: "emphasis", verticalContentAlignment: "center", selectAction: act("", "21id.open"), items: [words(n, { size: "medium", weight: "bolder", horizontalAlignment: "center" })] });

const COPY: Record<string, string[]> = {
  en: ["What do you need?", "Rooms", "Sign in with QR", "Face ID", "Register", "Scan with your phone", "Approve the sign-in in 21ID.", "Back"],
  ru: ["Что нужно?", "Переговорные", "Войти по QR", "Face ID", "Регистрация", "Наведите камеру телефона", "Подтвердите вход в 21ID.", "Назад"],
  uz: ["Nima kerak?", "Xonalar", "QR orqali kirish", "Face ID", "Roʻyxatdan oʻtish", "Telefon bilan skanerlang", "Kirishni 21ID’da tasdiqlang.", "Orqaga"],
};
const home = (lang: string) => {
  const [title, rooms, signin, face, register] = COPY[lang] ?? COPY.en!;
  return card([words(title!, { size: "large", weight: "bolder" }), { type: "ColumnSet", columns: [tile(rooms!), tile("Events")] }], [act(signin!, "21id.signin.qr", "positive"), act(face!, "21id.signin.face"), act(register!, "21id.register")]);
};
const signin = (lang: string) => {
  const c = COPY[lang] ?? COPY.en!;
  return card([words(c[5]!, { size: "medium", weight: "bolder", horizontalAlignment: "center" }), { type: "Image", url: "/api/terminal/images/qr", size: "stretch", horizontalAlignment: "center", altText: "QR" }, words(c[6]!, { size: "small", isSubtle: true, horizontalAlignment: "center" })], [act(c[7]!, "21id.home")]);
};

async function world(long: boolean) {
  const t = await testDb();
  await seed(t.db);
  if (long) await t.db.query("UPDATE rooms SET name = 'Большая переговорная имени Мирзо Улугбека', location = 'Корпус Б, третий этаж, левое крыло' WHERE id = 1");
  const owner = long ? { ...BOB, nickname: "abdurakhmanov-shakhzod.1998-long" } : BOB;
  await book(t.db, 1, NOW, 60, owner, NOW);
  for (const name of long ? ["maximilian-konstantinopolsky-21", "gulchehra.tursunboyeva-tashkent"] : []) await t.db.query("INSERT INTO participants (event_id, nickname) VALUES (1, ?)", [name]);
  await book(t.db, 1, NOW + 7200, 60, ALICE, NOW);
  await book(t.db, 2, NOW + 3600, 60, BOB, NOW);
  return harness(t.db, { screen: screenOf([1, 2, 3], [1]) });
}
const worlds = { plain: await world(false), long: await world(true) };

let state = 0;
let view = "rooms";
let signed = false;
let polls = 0;

Bun.serve({
  port: Number(process.env.PORT ?? 5199),
  hostname: "127.0.0.1",
  async fetch(request) {
    const path = new URL(request.url).pathname.replace("/api/terminal", "");
    const scenario = request.headers.get("authorization")?.replace("Bearer 21term_", "") ?? "";
    const body: any = request.method === "POST" ? await request.json().catch(() => ({})) : {};
    const session = () => (signed ? { token: "s", nickname: "alice", expires_in: scenario === "warn" ? 15 : 60, warn_s: 15 } : null);
    const reply = (v: object, title: string, more = {}) => Response.json({ state: `s${++state}`, view: v, title, refresh_s: null, toast: null, session: session(), camera: null, ...more });

    if (path === "/pair") return Response.json({ code: "K7QM-2F9D", pairing: "p", expires_in: 600, interval_s: 3 });
    if (path === "/pair/poll") return Response.json(++polls < 99 ? { status: "pending" } : { status: "paired", token: "21term_preview" });
    if (path === "/heartbeat") {
      if (scenario === "blocked") return Response.json({ code: "terminal_cloned" }, { status: 401 });
      // A new run of the panel starts signed out, on the home view.
      if (!body.beat) [view, signed] = ["rooms", false];
      return Response.json({ beat: "b", interval_s: 30, server_time: NOW, offset_s: 18000, expires_in: session()?.expires_in ?? null });
    }
    if (path === "/session/touch") return Response.json({ expires_in: session()?.expires_in ?? 60 });
    if (path === "/session") {
      signed = false;
      return new Response(null, { status: 204 });
    }
    if (path.startsWith("/images/")) return qr(Number(new URL(request.url).searchParams.get("w") ?? 480));

    const lang = body.lang ?? "en";
    const event: string | undefined = body.event;
    if (!event || event === "21id.home") {
      if (scenario === "warn") signed = true;
      return reply(home(lang), "Lobby");
    }
    if (event === "21id.signin.qr") return reply(signin(lang), "Lobby");
    if (scenario === "offline") return new Response("down", { status: 503 });
    if (scenario === "broken") return reply({ type: "AdaptiveCard", body: "broken" }, "Lobby");
    const h = worlds[scenario === "long" ? "long" : "plain"];
    const ask = () => h.screen({ view: event === "21id.open" ? "home" : view, event: event === "21id.open" ? undefined : event, values: body.values ?? {}, locale: lang }, signed ? "alice" : undefined);
    let answer = (await ask()).body;
    if (answer.navigate === "signin") {
      signed = true;
      answer = (await ask()).body;
    }
    view = answer.navigate;
    return reply(answer.view, "Room booking", { subtitle: answer.title, toast: answer.toast ?? null });
  },
});
console.log("ready");

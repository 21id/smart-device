# Smart device: room booking terminal

ESP32-S3 touch terminal (Guition ESP32-4848S040C_I, 480x480) plus a FastAPI/SQLite backend.
The firmware is a **21ID Screen**: it pairs with 21ID and draws the device apps that 21ID sends, with sign-in by
phone QR or face. Room booking is the [booking app](../booking-app) on such a screen. The backend below is the
earlier, self-contained booking server; the current firmware does not talk to it.

## Backend

```sh
cd backend
uv sync            # or: pip install -e .
cp settings.example.json settings.json   # campuses and devices
SMART_ADMIN_TOKEN=<16+ chars> \
ID_ISSUER=<https://issuer> ID_CLIENT_ID=<client id> \
uv run uvicorn main:app --host 0.0.0.0 --port 8000
uv run pytest      # tests
```

| Variable | Purpose |
| --- | --- |
| `SMART_DB` | SQLite path (default `smart.db`) |
| `SMART_SETTINGS` | path to settings JSON, or inline JSON (default `settings.json`) |
| `SMART_ADMIN_TOKEN` | password for `/admin` (min 16 chars; admin is disabled without it) |
| `ID_ISSUER`, `ID_CLIENT_ID`, `ID_SCOPE` | QR login (OAuth device flow); used when `TERMINAL_API_TOKEN` is not set |
| `TERMINAL_API_TOKEN`, `TERMINAL_PUBLIC_ORIGIN` | opt into the terminal QR flow instead of OAuth: backend calls auth-api private `POST /auth/terminal/{issue,poll,cancel}` (under `ID_AUTH_API`, which must include `/auth`) with this bearer token. Backend-only secret |
| `ID_AUTH_API` (e.g. `http://127.0.0.1:8000/auth`), `HARDWARE_PORTAL_TOKEN`, `HARDWARE_READER_TOKEN` | optional card login; tokens are 32+ chars. Without them the terminal is QR-only |

Devices authenticate with an opaque bearer secret. `settings.json` stores only its SHA-256:
`printf %s "$TOKEN" | shasum -a 256`. The API contract is the generated OpenAPI at `/openapi.json`.
Put the backend behind HTTPS; the firmware validates certificates. The backend virtualenv uses Python 3.13.

Terminal QR links are `https://<origin>/auth/scan#<lowercase UUIDv4>`. Approval is explicit: the portal `/scan` page
(verified signed-in student) or the Telegram bot (`/scan`, a pasted URL, or a photo of the QR). For an end-to-end
run on this machine (isolated Mongo `127.0.0.1:18764`, TLS proxy, checkers) see local/README.md.

## Firmware

Rust (esp toolchain), ESP-IDF v5.4.5, Slint software renderer. Install `espup`, `ldproxy`, `espflash`.

```sh
cd firmware
export SMART_WIFI_SSID=<ssid> SMART_WIFI_PASS=<pass>
# optional: SMART_API_URL=https://<host> (default https://app.21id.uz), SMART_LANG=en|ru|uz
cargo +esp build --release --target xtensa-esp32s3-espidf -Zbuild-std=std,panic_abort
cargo +esp run --release --target xtensa-esp32s3-espidf    # flash and monitor
# single merged image (bootloader + partitions + app) for offline flashing, written at 0x0:
espflash save-image --chip esp32s3 --merge --flash-size 16mb <elf> merged.bin
esptool --chip esp32s3 --port <PORT> write-flash 0x0 merged.bin
```

Local configuration: `cp config.example.env config.local.env`, fill it in (git-ignored, never commit it),
then `set -a; . ./config.local.env; set +a` before `cargo` or `uvicorn`. For an HTTPS backend on the LAN
with a private CA, set `SMART_CA_PEM=/path/to/ca.pem` (public certificate only): it is embedded at build
time as the trust anchor and replaces the public bundle; certificate and hostname validation stay on, and
the host name in `SMART_API_URL` must match the server certificate. `TERMINAL_API_TOKEN` and the 21ID
API token are backend-only: never set them in firmware or commit them.

Wi-Fi and API values can instead be stored in NVS namespace `smart` (keys `ssid`, `pass`, `url`,
`token` (written by pairing), each at most 255 bytes), which override the build-time values. `python3 local/provision.py` builds
an NVS image for the earlier backend (`temp-local/nvs.bin`, mode 600) from the same `SMART_WIFI_*`/`SMART_API_URL` variables and the
local device token, and prints the flash commands; it needs Espressif's `esp-idf-nvs-partition-gen`. Never commit them. `src/panel.c` (ST7701 RGB panel,
GT911 touch, UART) is built as an extra ESP-IDF component; board settings are in `sdkconfig.defaults`.
Host unit tests: `cargo test` (default target).

### Screenshots on a computer

The host build draws the same pixels. `preview/server.ts` stands in for 21ID (booking views come from the booking app,
the sign-in QR is made as 21ID makes it) and `preview.script` taps through it:

```sh
cd firmware
QR_PYTHON=<python with opencv, numpy, pillow> bun preview/server.ts &
SMART_API_URL=http://127.0.0.1:5199 SMART_DEVICE_TOKEN=21term_preview cargo run -- --script preview.script
bun preview/decode.ts <path to node_modules/jsqr> /tmp/21-panel-qr.png   # the QR reads back
```

The first run asks for a settings PIN; `SMART_SETTINGS_FILE` chooses where it is kept.

### First boot and settings

A blank build compiles and boots. Provision it on the device: the Settings screen (three taps on the title) asks
for a PIN (6000-round PBKDF2-HMAC-SHA256 with a random salt, retry throttle that survives reboot, auto-lock after
180 s). On first boot setup opens by itself and cannot be skipped until a six digit PIN is entered and confirmed.
Settings holds Wi-Fi SSID and password, the 21ID address and "Remove pairing". Values are written to NVS namespace
`smart`, read back, and only then does the device restart.

### Pairing with 21ID

Once online the screen shows a code; an administrator types it in 21ID (Settings, Screens). The token is stored in
NVS and never shown. A signed-in person is signed out after 60 seconds without a touch, with a 15-second warning.
A face camera is `../smart-cam` in "21ID screen camera" mode, added to the screen in 21ID admin; a door controller is
the same firmware in "Door controller" mode, paired in the booking app.

**Doors: the lock circuit must release by itself when power is lost and on a fire alarm.**

### Camera pairing and access control (earlier backend)

A door camera (`../smart-cam`) is a separate client with its own bearer secret; it never uses the terminal key.

1. Generate a random camera key, store only its SHA-256 in backend `settings.json` under `cameras`:
   `{"id": "door1", "token_sha256": "<hex>", "room_id": 3, "door_id": "<door or empty>"}`. The room comes
   from this entry, never from the request alone; an empty `door_id` disables unlock.
2. Allow it for a terminal: add its id to that device's `camera_ids` in `devices`.
3. Flash the camera (public image: the `smart-cam-merged.bin` asset of the GitHub release of `21id/smart-cam`, a merged bootloader + partitions + app file written at **0x0** with `esptool write-flash 0x0 smart-cam-merged.bin`) and enter the same key, `X-Room-Id`, door and HTTPS backend origin (see `smart-cam/README.md`).
4. Only the earlier firmware can ask it for a face match at check-in.

`POST /v1/camera/frame` takes a raw `image/jpeg` of at most 128 KiB with `Authorization: Bearer`, `X-Room-Id`,
`X-Door-Id`, `X-Mode` (`auto|button`), `X-Horizontal`, `X-Vertical` (10..100) and a fresh `X-Nonce`; it returns
`{status, unlock, nonce}` uncached. Nonces are single-use, frames are rate-limited per camera with a cooldown after
an unlock or denial, and any identity-service failure or timeout means no unlock. Frames are forwarded in memory
only (`ROOM_IDENTITY_URL`, `ROOM_IDENTITY_TOKEN`, both backend-only) and never stored or logged. A terminal check-in
may pass `cameras: [{id, horizontal, vertical}]` to `POST /v1/actions` for allowed cameras in the same room; only
check-in can be camera-completed, never book, report or cancel. Students are recognised by a one-time personal QR
(`/roomqr` in the Telegram bot, valid 60 s) or, on the button, by face for explicitly opted-in verified students
who move in front of the camera.

### Readiness limits

Current limits. Not built for the chip or exercised on hardware or against live services: panel firmware, camera firmware,
door controller, face matching, Telegram QR delivery. Camera approval is advisory until the backend roster and subject
re-check pass. The lock output of the camera must drive an isolated controller, not a lock directly.
The web-app room-identity routes must be restricted to the internal network at the proxy.

### Public and local artifacts

Public: source, `settings.example.json`, `config.example.env`. Local only (git-ignored): `config.local.env`,
`settings.json`, databases, keys and certificates, `temp-*` folders and the design `.svg` mock-ups in this folder.

## Wiring

Pinout reference: https://github.com/Figment-Sieve-Industries/esp32-4848s040-lab/blob/main/docs/02-pinout.md

- Display (ST7701, RGB565): B GPIO4,5,6,7,15; G 8,20,3,46,9,10; R 11,12,13,14,0; DE 18, VS 17, HS 16, PCLK 21; init over 3-wire SPI CS 39, SDA 47, SCL 48; backlight 38.
- Touch GT911: SDA 19, SCL 45 (no reset or interrupt pins; polled).
- PN532 reader (not used by the 21ID Screen firmware; HSU, 115200): board TX **GPIO1** to PN532 RX, board RX **GPIO2** from PN532 TX, plus 3V3 and GND. Set the PN532 to HSU mode.
- GPIO35-37 are octal PSRAM; GPIO19/20 are used by touch and display so native USB is unavailable (flash over the UART bridge); GPIO45 is a strapping pin.

## License

[MIT](./LICENSE). Not covered: the 21ID and School 21 names, logos and card artwork, and third-party fonts and images, which keep their own terms.

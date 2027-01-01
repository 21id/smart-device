// Reads the QR of a host screenshot as a phone would: bun preview/decode.ts <jsqr module dir> <shot.png>
import { inflateSync } from "node:zlib";
const [jsqrDir, file] = process.argv.slice(2);
const jsQR = (await import(`${jsqrDir}/dist/jsQR.js`)).default;
const png = Buffer.from(await Bun.file(file!).arrayBuffer());
const width = png.readUInt32BE(16);
const height = png.readUInt32BE(20);
// The host writes one IDAT, RGB, filter 0 on every row.
const idat = png.subarray(41, 41 + png.readUInt32BE(33));
const raw = inflateSync(idat);
const rgba = new Uint8ClampedArray(width * height * 4).fill(255);
for (let y = 0; y < height; y++)
  for (let x = 0; x < width; x++) rgba.set(raw.subarray(y * (width * 3 + 1) + 1 + x * 3, y * (width * 3 + 1) + 4 + x * 3), (y * width + x) * 4);
console.log(jsQR(rgba, width, height)?.data ?? "NO QR FOUND");

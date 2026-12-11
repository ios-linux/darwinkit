// Stopped fake devices of every type the hub draws (instance.rs reads var/device-a64-*/sim.env, model, runtime; pairs
// are var/device_pairs.json), for the browser tests: their frames (bezel, screen, corners) need no running device.
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

// name, device type, model id, screen w × h, runtime folder
export const FRAMES = [
  ["f-iphone", "iPhone 17 Pro", "iPhone18,1", 1206, 2622, "ios-27.2-24B8117-arm64"],
  ["f-ipad", "iPad Air 11-inch (M3)", "iPad15,3", 1640, 2360, "ios-27.2-24B8117-arm64"],
  ["f-tv", "Apple TV 4K (3rd generation) (at 1080p)", "AppleTV14,1", 1920, 1080, "tvos-27.2-24K150-arm64"],
  ["f-watch46", "Apple Watch Series 11 (46mm)", "Watch7,18", 416, 496, "watchos-27.2-24S118-arm64"],
  ["f-watch42", "Apple Watch Series 11 (42mm)", "Watch7,17", 374, 446, "watchos-27.2-24S118-arm64"],
  ["f-vision", "Apple Vision Pro (at 1080p)", "RealityDevice14,1", 1920, 1080, "xros-27.2-24N120-arm64"],
  ["f-duo", "iPhone Duo", "iPhone19,4", 1398, 2034, "ios-27.2-24B91016s-arm64"],
  // an iPhone with its watch beside it
  ["f-pairphone", "iPhone 17 Pro", "iPhone18,1", 1206, 2622, "ios-27.2-24B8117-arm64"],
  ["f-pairwatch", "Apple Watch Series 12 (46mm)", "Watch8,3", 416, 496, "watchos-27.2-24S118-arm64"],
];

const udid = (i) => `00000000-0000-4000-8000-${String(0xf000 + i).padStart(12, "0")}`;

/// Writes the fake devices (and the pair) under <root>/var
export function makeFakeDevices(root) {
  FRAMES.forEach(([name, model, id, w, h, runtime], i) => {
    const d = join(root, "var", "device-a64-" + name);
    mkdirSync(join(d, "data/var/log"), { recursive: true });
    writeFileSync(join(d, "sim.env"), `SIMULATOR_UDID=${udid(i)}\nSIMULATOR_MODEL_IDENTIFIER=${id}\nSIMULATOR_MAINSCREEN_WIDTH=${w}\nSIMULATOR_MAINSCREEN_HEIGHT=${h}\n`);
    writeFileSync(join(d, "name"), name + "\n");
    writeFileSync(join(d, "model"), model + "\n");
    writeFileSync(join(d, "runtime"), runtime + "\n");
  });
  const p = FRAMES.findIndex((f) => f[0] === "f-pairphone"), w = FRAMES.findIndex((f) => f[0] === "f-pairwatch");
  writeFileSync(join(root, "var/device_pairs.json"), JSON.stringify({ pairs: { "00000000-0000-4000-8000-00000000AAAA": { companion: udid(p), gizmo: udid(w), active: true, together: true } } }));
}

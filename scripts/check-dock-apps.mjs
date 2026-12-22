// Self-check for src/lib/dockApps.ts (Node >= 23 strips the TypeScript types): node scripts/check-dock-apps.mjs
import assert from "node:assert/strict";
import { exeKey, moveId, orderApps, stepVolume } from "../src/lib/dockApps.ts";

// Volume step: wheel up = louder, clamped to 0..100, only 1 / 2 / 5.
assert.equal(stepVolume(40, -100, 5), 45);
assert.equal(stepVolume(40, 100, 2), 38);
assert.equal(stepVolume(98, -100, 5), 100);
assert.equal(stepVolume(1, 100, 5), 0);
assert.equal(stepVolume(0, 100, 1), 0);
assert.equal(stepVolume(100, -100, 1), 100);
assert.equal(stepVolume(50, 0, 5), 50);
assert.equal(stepVolume(50, -1, 7), 55); // unknown step -> 5
assert.equal(stepVolume(44.6, -1, 1), 46);

assert.equal(exeKey("C:\\Apps\\Spotify.exe"), "spotify");
assert.equal(exeKey("Brave._crx_example"), exeKey("brave.exe"));
assert.equal(exeKey("MSEdge._crx_example"), "msedge");
assert.equal(exeKey("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"), "microsoft.zunemusic");

// Order: saved ids first, the rest keep the backend order; max keeps the first N.
const apps = ["a", "b", "c", "d"].map((id) => ({ id }));
const ids = (list) => list.map((x) => x.id).join("");
assert.equal(ids(orderApps(apps, [])), "abcd");
assert.equal(ids(orderApps(apps, ["c", "a"])), "cabd");
assert.equal(ids(orderApps(apps, ["gone", "d"])), "dabc");
assert.equal(ids(orderApps(apps, ["c", "a"], 2)), "ca");
assert.equal(ids(orderApps(apps, [], 10)), "abcd");

assert.deepEqual(moveId(["a", "b", "c", "d"], 0, 2), ["b", "c", "a", "d"]);
assert.deepEqual(moveId(["a", "b", "c", "d"], 3, 0), ["d", "a", "b", "c"]);
assert.deepEqual(moveId(["a", "b"], 1, 9), ["a", "b"]);

console.log("dock apps: ok");

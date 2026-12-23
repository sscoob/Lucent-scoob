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

import { scrollDestination, seekTarget } from "../src/lib/dockApps.ts";
import { samePayload, pollSnapshot } from "../src/lib/snapshots.ts";
assert.equal(scrollDestination(-25, 30, 40, true), -40);
assert.equal(scrollDestination(-25, -30, 40, true), 0);
assert.equal(scrollDestination(100, 1, 25, false), 25);
assert.equal(seekTarget(1, 10, 30, 8000), 0);
assert.equal(seekTarget(25, 10, 30, 8001), 4001);
assert.equal(seekTarget(80, 10, 30, 8000), 8000);
assert.equal(seekTarget(80, 10, 0, 8000), 0);
const appList = [{ id: "A", windows: [{ active: true, title: "Now" }], path: null }];
assert.ok(samePayload(appList, structuredClone(appList)));
assert.ok(!samePayload(appList, [{ ...appList[0], windows: [{ active: false, title: "Now" }] }]));
assert.ok(!samePayload([1, 2], [2, 1]));
assert.ok(!samePayload([], {}));
assert.ok(!samePayload({ a: null }, { b: null }));
let reads = 0;
const accepted = [];
const poll = pollSnapshot(async () => ++reads, (v) => accepted.push(v));
const firstRead = poll.load();
void poll.load();
poll.invalidate();
await Promise.all([firstRead, poll.load()]);
assert.deepEqual(accepted, [2]);
const stale = pollSnapshot(async () => { throw Error("offline"); }, assert.fail, () => accepted.push("error"));
const rejected = stale.load();
stale.invalidate();
await rejected;
await stale.load();
assert.deepEqual(accepted, [2, "error"]);
console.log("Scroll, seeking and stale poll checks passed");

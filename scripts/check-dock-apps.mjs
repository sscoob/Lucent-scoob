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
import { createSettingsPatcher, samePayload, pollSnapshot } from "../src/lib/snapshots.ts";
import { enqueueWrite, mergeCoverKept, subscribeWithReady } from "../src/lib/hubSync.ts";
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

// createSettingsPatcher: serialization, resolved write-back, and rollback without poisoning
{
  let stored = { theme: "dark", size: 1, extra: "init" };
  let applied = structuredClone(stored);
  const history = [];
  const patch = createSettingsPatcher(
    () => applied,
    async (next) => {
      await new Promise((r) => setTimeout(r, 10));
      if (next.size < 0) throw new Error("invalid size");
      stored = { ...next, extra: `saved-${next.size}` };
      return stored;
    },
    (s) => {
      applied = s;
      history.push(structuredClone(s));
    },
  );
  const [r1, r2] = await Promise.all([
    patch((s) => ({ ...s, theme: "light" })),
    patch((s) => ({ ...s, size: s.size + 1 })),
  ]);
  assert.deepEqual(r1, { theme: "light", size: 1, extra: "saved-1" });
  assert.deepEqual(r2, { theme: "light", size: 2, extra: "saved-2" });
  assert.deepEqual(applied, r2);
  await assert.rejects(patch((s) => ({ ...s, size: -1 })), /invalid size/);
  assert.deepEqual(applied, r2);
  const r3 = await patch((s) => ({ ...s, size: 5 }));
  assert.deepEqual(r3, { theme: "light", size: 5, extra: "saved-5" });
  assert.deepEqual(applied, r3);
  assert.equal(history.at(-1).extra, "saved-5");
}

// hubSync helpers: disposal gating, write serialization, and coverKept identity checks
{
  let unlistenCalled = false;
  let readyCalled = false;
  let delivered = [];
  let resolveReg;
  const off = subscribeWithReady(
    (cb) => new Promise((r) => { resolveReg = () => { cb("late"); r(() => { unlistenCalled = true; }); }; }),
    (v) => delivered.push(v),
    () => { readyCalled = true; },
  );
  off();
  resolveReg();
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(unlistenCalled, true);
  assert.equal(readyCalled, false);
  assert.deepEqual(delivered, []);

  const q = enqueueWrite();
  const order = [];
  await assert.rejects(q(async () => { order.push(1); throw new Error("boom"); }), /boom/);
  await q(async () => { order.push(2); });
  assert.deepEqual(order, [1, 2]);

  const cur = { sourceApp: "spotify", title: "A", artist: "B", thumbnail: "data:img" };
  assert.equal(mergeCoverKept({ sourceApp: "spotify", title: "A", artist: "B", thumbnail: null, coverKept: true }, cur).thumbnail, "data:img");
  assert.equal(mergeCoverKept({ sourceApp: "spotify", title: "Other", artist: "B", thumbnail: null, coverKept: true }, cur).thumbnail, null);
}
console.log("Scroll, seeking, stale poll, settings patcher and hubSync checks passed");

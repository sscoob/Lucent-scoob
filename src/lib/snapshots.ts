/** Compare acyclic IPC payloads without building two JSON strings per poll. */
export function samePayload(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (!a || !b || typeof a !== "object" || typeof b !== "object") return false;
  if (Array.isArray(a)) return Array.isArray(b) && a.length === b.length && a.every((v, i) => samePayload(v, b[i]));
  if (Array.isArray(b)) return false;
  const left = a as Record<string, unknown>;
  const right = b as Record<string, unknown>;
  const keys = Object.keys(left);
  return keys.length === Object.keys(right).length && keys.every((k) => Object.hasOwn(right, k) && samePayload(left[k], right[k]));
}

/** Skip overlapping polls and discard replies after a newer local edit or unmount. */
export function pollSnapshot<T>(read: () => Promise<T>, accept: (value: T) => void, fail?: (error: unknown) => void) {
  let pending: number | undefined;
  let revision = 0;
  const load = async () => {
    if (pending === revision) return;
    const at = revision;
    pending = at;
    try {
      const value = await read();
      if (at === revision) accept(value);
    } catch (error) {
      if (at === revision) fail?.(error);
    } finally {
      if (pending === at) pending = undefined;
    }
  };
  return { load, invalidate: () => { revision++; } };
}

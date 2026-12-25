// Pure synchronization helpers for window-local stores and IPC subscriptions (self-check: node scripts/check-dock-apps.mjs).

/**
 * Wrap an async event registration (`register`) with disposal gating:
 * - Queued events arriving after cleanup are ignored.
 * - `ready()` runs only after registration settles and only if not yet disposed.
 * - If cleanup ran before registration resolved, the resolved unlisten fn is invoked immediately.
 */
export function subscribeWithReady<T>(
  register: (handler: (payload: T) => void) => Promise<() => void>,
  handler: (payload: T) => void,
  ready?: () => void,
): () => void {
  let disposed = false;
  let unlisten: (() => void) | null = null;
  void register((payload) => {
    if (!disposed) handler(payload);
  })
    .then((fn) => {
      if (disposed) {
        fn();
        return;
      }
      unlisten = fn;
      ready?.();
    })
    .catch(() => undefined);
  return () => {
    disposed = true;
    if (unlisten) {
      const fn = unlisten;
      unlisten = null;
      fn();
    }
  };
}

/** Bind `subscribeWithReady` to a specific event registration function. */
export function createDisposedSubscribe<T>(
  register: (handler: (payload: T) => void) => Promise<() => void>,
): (handler: (payload: T) => void, ready?: () => void) => () => void {
  return (handler, ready) => subscribeWithReady(register, handler, ready);
}

/**
 * Serialize async read-modify-write operations so rapid concurrent writes
 * execute strictly in order and a single failure never stalls later writes.
 */
export function enqueueWrite(): <T>(task: () => Promise<T>) => Promise<T> {
  let tail: Promise<unknown> = Promise.resolve();
  return <T>(task: () => Promise<T>): Promise<T> => {
    const next = tail.then(task);
    tail = next.catch(() => undefined);
    return next;
  };
}

export interface MediaTrackRef {
  sourceApp: string;
  title: string;
  artist: string;
  thumbnail: string | null;
}

/** True when two media snapshots describe the same track identity. */
export function sameMediaTrack(
  a: Pick<MediaTrackRef, "sourceApp" | "title" | "artist">,
  b: Pick<MediaTrackRef, "sourceApp" | "title" | "artist">,
): boolean {
  return a.sourceApp === b.sourceApp && a.title === b.title && a.artist === b.artist;
}

/**
 * Merge an incoming `media:state` event (which may omit `thumbnail` with `coverKept: true`)
 * against the current window's media state. Reuses `current.thumbnail` ONLY when `coverKept`
 * is set, the track identity matches, and `current.thumbnail` is non-empty.
 */
export function mergeCoverKept<T extends MediaTrackRef>(
  incoming: T & { coverKept?: boolean },
  current: T,
): Omit<T, "coverKept"> {
  const { coverKept, ...rest } = incoming;
  if (coverKept && sameMediaTrack(rest, current) && Boolean(current.thumbnail)) {
    return { ...rest, thumbnail: current.thumbnail };
  }
  return rest;
}

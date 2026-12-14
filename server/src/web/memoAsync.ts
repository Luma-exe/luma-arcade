// Remembers a slow async answer for a while; overlapping callers share one run.
// Failed runs are not kept.
const all = new Set<{ clear: () => void }>();

export interface Memo<T> {
  (): Promise<T>;
  clear: () => void;
}

export function memoAsync<T>(ms: number, fn: () => Promise<T>): Memo<T> {
  let saved: { at: number; promise: Promise<T> } | null = null;
  const get = (() => {
    if (saved && Date.now() - saved.at < ms) return saved.promise;
    const promise = fn();
    const entry = { at: Date.now(), promise };
    saved = entry;
    promise.catch(() => {
      if (saved === entry) saved = null;
    });
    return promise;
  }) as Memo<T>;
  get.clear = () => {
    saved = null;
  };
  all.add(get);
  return get;
}

/** Forget every memo (something changed on the host). */
export function clearAllMemos(): void {
  for (const m of all) m.clear();
}

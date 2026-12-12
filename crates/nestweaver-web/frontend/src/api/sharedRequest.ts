/**
 * One in-flight request per key, shared by every consumer that asks while it
 * is outstanding (nw-1133).
 *
 * A selection is described by several components at once (detail panel,
 * breadcrumb, preview card, source previews), each of which used to issue the
 * same read itself. Callers now join one request. Only requests in flight are
 * shared: once it settles the entry is dropped, so a later caller (navigating
 * away and back, a graph update) revalidates with a fresh read.
 *
 * Each caller brings its own signal. Aborting it detaches that caller; the
 * request itself is aborted only when its last caller has detached.
 */
interface Entry {
  promise: Promise<unknown>;
  controller: AbortController;
  consumers: number;
}

const inflight = new Map<string, Entry>();

export function sharedRequest<T>(
  key: string,
  start: (signal: AbortSignal) => Promise<T>,
  signal?: AbortSignal,
): Promise<T> {
  if (signal?.aborted) return Promise.reject(signal.reason ?? new DOMException("Aborted", "AbortError"));
  let entry = inflight.get(key);
  if (!entry) {
    const controller = new AbortController();
    const created: Entry = { promise: Promise.resolve(), controller, consumers: 0 };
    created.promise = start(controller.signal).finally(() => {
      if (inflight.get(key) === created) inflight.delete(key);
    });
    // Callers handle rejection; keep the shared promise itself from being reported twice.
    created.promise.catch(() => undefined);
    inflight.set(key, created);
    entry = created;
  }
  const joined = entry;
  joined.consumers += 1;
  let detached = false;
  const detach = () => {
    if (detached) return;
    detached = true;
    joined.consumers -= 1;
    if (joined.consumers === 0) {
      if (inflight.get(key) === joined) inflight.delete(key);
      joined.controller.abort();
    }
  };
  const result = joined.promise as Promise<T>;
  if (!signal) return result.finally(detach);
  // Each caller rejects as soon as its own signal aborts, even while others
  // still share the request.
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => {
      detach();
      reject(signal.reason ?? new DOMException("Aborted", "AbortError"));
    };
    signal.addEventListener("abort", onAbort, { once: true });
    result.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        detach();
        resolve(value);
      },
      (error: unknown) => {
        signal.removeEventListener("abort", onAbort);
        detach();
        reject(error);
      },
    );
  });
}

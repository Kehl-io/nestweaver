import assert from "node:assert/strict";
import test from "node:test";
import { sharedRequest } from "./sharedRequest.ts";

interface Fetch {
  signal: AbortSignal;
  finish: (value: string) => void;
}

// A counting fake fetcher that respects its AbortSignal.
function fakeFetcher() {
  const fetches: Fetch[] = [];
  const fetcher = (signal: AbortSignal) =>
    new Promise<string>((resolve, reject) => {
      fetches.push({ signal, finish: resolve });
      signal.addEventListener("abort", () => reject(new DOMException("Aborted", "AbortError")), { once: true });
    });
  return { fetches, fetcher };
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

test("two callers share one fetch", async () => {
  const { fetches, fetcher } = fakeFetcher();
  const a = new AbortController();
  const b = new AbortController();
  const pa = sharedRequest("shared", fetcher, a.signal);
  const pb = sharedRequest("shared", fetcher, b.signal);
  assert.equal(fetches.length, 1);
  fetches[0].finish("one");
  assert.deepEqual([await pa, await pb], ["one", "one"]);
});

test("aborting one caller keeps the fetch alive and rejects that caller at once", async () => {
  const { fetches, fetcher } = fakeFetcher();
  const a = new AbortController();
  const b = new AbortController();
  const pa = sharedRequest("abort-one", fetcher, a.signal);
  const pb = sharedRequest("abort-one", fetcher, b.signal);
  let aName = "pending";
  pa.catch((error: Error) => {
    aName = error.name;
  });
  a.abort();
  await tick();
  assert.equal(aName, "AbortError");
  assert.equal(fetches[0].signal.aborted, false);
  fetches[0].finish("two");
  assert.equal(await pb, "two");
});

test("aborting a caller rejects with its signal's reason", async () => {
  const { fetcher } = fakeFetcher();
  const a = new AbortController();
  const reason = new Error("custom reason");
  const pa = sharedRequest("abort-reason", fetcher, a.signal);
  const settled = assert.rejects(pa, (error) => error === reason);
  a.abort(reason);
  await settled;
});

test("aborting both callers aborts the underlying fetch", async () => {
  const { fetches, fetcher } = fakeFetcher();
  const a = new AbortController();
  const b = new AbortController();
  const pa = sharedRequest("abort-both", fetcher, a.signal);
  const pb = sharedRequest("abort-both", fetcher, b.signal);
  pa.catch(() => undefined);
  pb.catch(() => undefined);
  a.abort();
  assert.equal(fetches[0].signal.aborted, false);
  b.abort();
  assert.equal(fetches[0].signal.aborted, true);
  await tick();
});

test("a call after settle starts a fresh fetch", async () => {
  const { fetches, fetcher } = fakeFetcher();
  const first = sharedRequest("settle", fetcher);
  fetches[0].finish("first");
  assert.equal(await first, "first");
  const second = sharedRequest("settle", fetcher);
  assert.equal(fetches.length, 2);
  fetches[1].finish("second");
  assert.equal(await second, "second");
});

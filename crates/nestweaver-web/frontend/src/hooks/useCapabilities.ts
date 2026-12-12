import { useEffect, useState } from "react";
import { api } from "../api/client";
import { readOnlyFromCapabilities } from "../api/capabilities";

// One request per page load, shared by every caller. A failure resolves to
// "writable": the server still refuses a write it cannot accept.
let readOnlyRequest: Promise<boolean> | null = null;

function loadReadOnly(): Promise<boolean> {
  readOnlyRequest ??= api
    .capabilities()
    .then(readOnlyFromCapabilities)
    .catch(() => false);
  return readOnlyRequest;
}

/**
 * Whether the server is a read-only snapshot replica, from
 * `GET /api/v1/capabilities` (nw-1013). `false` until the reply arrives.
 */
export function useReadOnlyReplica(): boolean {
  const [readOnly, setReadOnly] = useState(false);
  useEffect(() => {
    let live = true;
    loadReadOnly().then((value) => {
      if (live) setReadOnly(value);
    });
    return () => {
      live = false;
    };
  }, []);
  return readOnly;
}

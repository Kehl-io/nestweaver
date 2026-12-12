/** The subset of `GET /api/v1/capabilities` the UI reads. */
export interface Capabilities {
  federated?: boolean;
  read_only?: boolean;
}

/**
 * The server's own words for a refused perspective write on a read-only
 * snapshot replica (the 403 body's `message`), reused as the explanation on
 * the controls it disables (nw-1013).
 */
export const READ_ONLY_PERSPECTIVE_MESSAGE =
  "this daemon serves a read-only snapshot replica; perspective writes are not available";

/**
 * Whether a capabilities reply says writes are refused. Only an explicit
 * `read_only: true` counts: an older server, a malformed body or a failed
 * request leaves the controls enabled, and the server still refuses a write
 * itself with the message above.
 */
export function readOnlyFromCapabilities(body: unknown): boolean {
  return (
    typeof body === "object" &&
    body !== null &&
    (body as { read_only?: unknown }).read_only === true
  );
}

import assert from "node:assert/strict";
import test from "node:test";
import { READ_ONLY_PERSPECTIVE_MESSAGE, readOnlyFromCapabilities } from "./capabilities.ts";

test("only an explicit read_only: true disables writes", () => {
  assert.equal(readOnlyFromCapabilities({ read_only: true, federated: false }), true);
  assert.equal(readOnlyFromCapabilities({ read_only: false }), false);
  // An older server without the field, or a body that is not a capabilities
  // object, leaves the controls enabled.
  assert.equal(readOnlyFromCapabilities({ federated: true }), false);
  assert.equal(readOnlyFromCapabilities({ read_only: "true" }), false);
  assert.equal(readOnlyFromCapabilities(null), false);
  assert.equal(readOnlyFromCapabilities(undefined), false);
  assert.equal(readOnlyFromCapabilities("read_only"), false);
});

test("the explanation uses the server's own refusal words", () => {
  assert.equal(
    READ_ONLY_PERSPECTIVE_MESSAGE,
    "this daemon serves a read-only snapshot replica; perspective writes are not available",
  );
});

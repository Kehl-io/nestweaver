import { ApiError } from "../api/errors";
import { api } from "../api/client";
import type { Tag } from "../api/types";

// A tag's name is needed by the detail heading, the breadcrumb and the
// preview card. It is known as soon as a tag is selected from the Notes
// explorer (which has just read the catalog), so that read is remembered here
// instead of being repeated. A deep link has no catalog yet: it is resolved
// with one read of `/api/v1/brain/tags`, shared by every consumer that asks
// while it is in flight. The name never depends on the list of the tag's
// notes, so a failing list cannot lose it.

let known = new Map<string, Tag>();
let catalogRequest: Promise<void> | null = null;

/** Remember the tag catalog a caller has just read. */
export function rememberTags(tags: readonly Tag[]): void {
  known = new Map(tags.map((tag) => [tag.uid, tag]));
}

/** Forget what was learned (the graph changed, or the workspace was left). */
export function clearTagCatalog(): void {
  known = new Map();
}

/** The tag with this uid; a 404 `ApiError` when the catalog has no such tag. */
export async function lookupTag(uid: string): Promise<Tag> {
  let tag = known.get(uid);
  if (!tag) {
    if (!catalogRequest) {
      catalogRequest = api
        .brainTags()
        .then(rememberTags)
        .finally(() => {
          catalogRequest = null;
        });
    }
    await catalogRequest;
    tag = known.get(uid);
  }
  if (!tag) throw new ApiError(404, "Tag not found");
  return tag;
}

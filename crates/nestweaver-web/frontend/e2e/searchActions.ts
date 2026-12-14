import { expect, type Locator, type Page } from "@playwright/test";

// nw-irf1: the Detail, Explore and Add actions are a toolbar below the search
// listbox that acts on the active option, not buttons inside each option.
// A click or tap selects an option (it does not explore), a double-click
// explores, and hover only highlights.

export function searchActionsToolbar(page: Page): Locator {
  return page.getByRole("toolbar", { name: "Search result actions" });
}

export async function clickSearchAction(
  page: Page,
  option: Locator,
  name: "Detail" | "Explore" | "Add",
): Promise<void> {
  const uid = name === "Detail" ? await option.getAttribute("data-uid") : null;
  // Selecting is a click; it must not explore or close the popup.
  await option.click();
  await expect(option).toHaveAttribute("aria-selected", "true");
  const button = searchActionsToolbar(page).getByRole("button", { name, exact: true });
  // Travel to the toolbar as a real pointer does, so the path crosses the
  // options below the selected one. Crossing must not retarget the action.
  // The click above left the pointer at the option's centre, so the sweep
  // starts there. Each step waits for a rendered frame, and the e2e graph
  // animates continuously, so keep the round trips around it to the minimum.
  const to = await button.boundingBox();
  if (!to) throw new Error(`the ${name} toolbar button has no box`);
  await page.mouse.move(to.x + to.width / 2, to.y + to.height / 2, { steps: 10 });
  // The clicked option is still the active one.
  await expect(option).toHaveAttribute("aria-selected", "true");
  await button.click();
  if (name === "Detail") {
    // The opened target is the clicked option's, not one crossed on the way.
    await expect.poll(() => new URL(page.url()).searchParams.get("node") ?? "").toBe(uid ?? "");
  }
}

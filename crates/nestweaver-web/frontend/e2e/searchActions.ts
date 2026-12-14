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
  const uid = await option.getAttribute("data-uid");
  // Selecting is a click; it must not explore or close the popup.
  await option.click();
  await expect(option).toHaveAttribute("aria-selected", "true");
  const button = searchActionsToolbar(page).getByRole("button", { name, exact: true });
  await expect(button).toBeEnabled();
  // Travel to the toolbar as a real pointer does, so the path crosses the
  // options below the selected one. Crossing must not retarget the action.
  const from = await option.boundingBox();
  const to = await button.boundingBox();
  if (from && to) {
    await page.mouse.move(from.x + from.width / 2, from.y + from.height / 2);
    await page.mouse.move(to.x + to.width / 2, to.y + to.height / 2, { steps: 10 });
  }
  // The clicked option is still the active one.
  await expect(option).toHaveAttribute("aria-selected", "true");
  await button.click();
  if (name === "Detail") {
    // The opened target is the clicked option's, not one crossed on the way.
    await expect.poll(() => new URL(page.url()).searchParams.get("node") ?? "").toBe(uid ?? "");
  }
}

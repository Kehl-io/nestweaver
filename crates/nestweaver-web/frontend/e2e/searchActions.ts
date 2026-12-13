import { expect, type Locator, type Page } from "@playwright/test";

// nw-irf1: the Detail, Explore and Add actions are a toolbar below the search
// listbox that acts on the active option, not buttons inside each option.
// Hovering an option makes it the active one.

export function searchActionsToolbar(page: Page): Locator {
  return page.getByRole("toolbar", { name: "Search result actions" });
}

export async function clickSearchAction(
  page: Page,
  option: Locator,
  name: "Detail" | "Explore" | "Add",
): Promise<void> {
  // A fresh pointer move, so a stationary pointer still activates the option.
  await page.mouse.move(0, 0);
  await option.hover();
  const button = searchActionsToolbar(page).getByRole("button", { name, exact: true });
  await expect(button).toBeEnabled();
  await button.click();
}

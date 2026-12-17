/**
 * Browser (M1) end-to-end — the PRODUCTION App against the browser-side
 * Tauri IPC mock (e2e/tauri-mock.ts), per the acceptance gates:
 * two-pane layout at 760×460 AND 1180×740, responsive column drop,
 * keyboard navigation, dialog focus trap, and copy-queue row states
 * including the Replace-on-exists flow (real collision semantics in the
 * mock FS: studio-mac:/notes.txt collides with local notes.txt).
 */
import { test, expect, type Page } from '@playwright/test';

const APP_URL = 'http://localhost:1420/e2e/app.e2e.html';

async function openFilesView(page: Page, qs = '') {
  await page.goto(qs ? `${APP_URL}?${qs}` : APP_URL);
  await page.getByRole('tab', { name: 'Files' }).click();
  const view = page.getByTestId('browser-view');
  await expect(view).toBeVisible();
  // Left pane starts on the local root listing.
  await expect(page.getByTestId('pane-left').getByText('notes.txt')).toBeVisible();
  return view;
}

function pane(page: Page, id: 'left' | 'right') {
  return page.getByTestId(`pane-${id}`);
}

async function focusList(page: Page, id: 'left' | 'right') {
  const list = pane(page, id).locator('.pane-list');
  await list.focus();
  return list;
}

function machineMenu(page: Page, id: 'left' | 'right') {
  return page.locator(`.machine-menu[data-pane-id="${id}"]`);
}

async function pickMachine(page: Page, id: 'left' | 'right', name: string) {
  const trigger = pane(page, id).locator('.machine-picker-button');
  await trigger.click();
  const controlsId = await trigger.getAttribute('aria-controls');
  expect(controlsId).toBeTruthy();
  const menu = machineMenu(page, id);
  await expect(menu).toBeVisible();
  await expect(menu).toHaveAttribute('id', controlsId!);
  await menu.getByText(name, { exact: true }).click();
}

test.describe('browser layout', () => {
  test('panes side by side; column drop follows the QML thresholds per pane width', async ({ page }) => {
    // Default window 1180×740: with the 260px Sidebar each pane is ~390px —
    // size column kept (>300), date column dropped (<=440). FilePane.qml:67-71
    // thresholds are per-PANE width (container queries), not window width.
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    const l = await pane(page, 'left').boundingBox();
    const r = await pane(page, 'right').boundingBox();
    expect(l).toBeTruthy();
    expect(r).toBeTruthy();
    // Side by side: right pane starts after the left ends.
    expect(r!.x).toBeGreaterThan(l!.x + l!.width - 1);
    const time = pane(page, 'left').locator('.pane-row .col-time').first();
    const size = pane(page, 'left').locator('.pane-row .col-size').first();
    expect(l!.width).toBeGreaterThan(300);
    expect(l!.width).toBeLessThanOrEqual(440);
    await expect(size).toBeVisible();
    await expect(time).toBeHidden();
    // No page-level horizontal overflow.
    let overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - window.innerWidth,
    );
    expect(overflow).toBeLessThanOrEqual(0);

    // Wider window → panes cross 440 → the date column returns (live resize).
    await page.setViewportSize({ width: 1700, height: 800 });
    const wide = await pane(page, 'left').boundingBox();
    expect(wide!.width).toBeGreaterThan(440);
    await expect(time).toBeVisible();
    await expect(size).toBeVisible();
  });

  test('minimum 760×460: panes fit, both meta columns drop, names keep room', async ({ page }) => {
    await page.setViewportSize({ width: 760, height: 460 });
    await openFilesView(page);
    const l = await pane(page, 'left').boundingBox();
    const r = await pane(page, 'right').boundingBox();
    expect(l).toBeTruthy();
    expect(r).toBeTruthy();
    expect(r!.x).toBeGreaterThan(l!.x + l!.width - 1);
    // Each pane is ~180px: date AND size drop (<=300), names keep their room.
    expect(l!.width).toBeLessThanOrEqual(300);
    await expect(pane(page, 'left').locator('.pane-row .col-time').first()).toBeHidden();
    await expect(pane(page, 'left').locator('.pane-row .col-size').first()).toBeHidden();
    await expect(pane(page, 'left').locator('.pane-row .col-name').first()).toBeVisible();
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - window.innerWidth,
    );
    expect(overflow).toBeLessThanOrEqual(0);
  });
});

test.describe('browser keyboard navigation', () => {
  test('j/k move the cursor, Enter descends, Backspace goes up, Space marks, Tab switches panes', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    await focusList(page, 'left');

    // Rows: Documents (dir), notes.txt, photo.jpg — cursor starts on row 0.
    const rows = pane(page, 'left').locator('.pane-row');
    await expect(rows.nth(0)).toHaveClass(/cursor/);
    await page.keyboard.press('j');
    await expect(rows.nth(1)).toHaveClass(/cursor/);
    await page.keyboard.press('ArrowDown');
    await expect(rows.nth(2)).toHaveClass(/cursor/);
    await page.keyboard.press('k');
    await expect(rows.nth(1)).toHaveClass(/cursor/);
    await page.keyboard.press('Home');
    await expect(rows.nth(0)).toHaveClass(/cursor/);

    // Space marks the row under the cursor; footer counts it.
    await page.keyboard.press(' ');
    await expect(pane(page, 'left').locator('.pane-footer')).toContainText('1 marked');
    // Escape cascade: first Esc clears marks.
    await page.keyboard.press('Escape');
    await expect(pane(page, 'left').locator('.pane-footer')).not.toContainText('marked');

    // Enter descends into Documents, Backspace comes back up.
    // (Space advanced the cursor to row 1 and Escape only cleared marks,
    // so return to the top row first.)
    await page.keyboard.press('Home');
    await page.keyboard.press('Enter');
    await expect(pane(page, 'left').locator('.path-display')).toHaveText('/Documents');
    await expect(pane(page, 'left').getByText('report.pdf')).toBeVisible();
    await page.keyboard.press('Backspace');
    await expect(pane(page, 'left').locator('.path-display')).toHaveText('/');
    // goUp selects the folder we came from.
    await expect(rows.nth(0)).toHaveClass(/cursor/);

    // Native Tab leaves the list into footer controls (no Tab trap), while F6 switches panes directly.
    await expect(pane(page, 'left')).toHaveAttribute('data-active', 'true');
    await page.keyboard.press('Tab');
    await expect(pane(page, 'left').getByRole('button', { name: 'New folder' })).toBeFocused();
    await page.keyboard.press('F6');
    await expect(pane(page, 'right')).toHaveAttribute('data-active', 'true');
    await expect(pane(page, 'left')).toHaveAttribute('data-active', 'false');
    await expect(pane(page, 'right').locator('.pane-list')).toBeFocused();
  });
});

test.describe('browser dialogs', () => {
  test('mkdir dialog traps focus, validates names, and Escape closes', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    await focusList(page, 'left');
    await page.keyboard.press('n');

    const dialog = page.getByRole('dialog');
    await expect(dialog.getByText('New folder')).toBeVisible();

    // Invalid name keeps the dialog open with an inline problem.
    await dialog.getByPlaceholder('Folder name').fill('bad/name');
    await dialog.getByRole('button', { name: 'Create' }).click();
    await expect(dialog.getByRole('alert')).toContainText('slash');
    await expect(dialog.getByText('New folder')).toBeVisible();

    // Focus trap: Tab cycles strictly inside the dialog.
    const focusables = dialog.locator('input, button');
    const count = await focusables.count();
    const seen = new Set<string>();
    for (let i = 0; i < count * 2; i++) {
      await page.keyboard.press('Tab');
      const inDialog = await page.evaluate(() => {
        const d = document.querySelector('[role="dialog"]');
        return !!d && d.contains(document.activeElement);
      });
      expect(inDialog).toBe(true);
      const id = await page.evaluate(() =>
        document.activeElement ? (document.activeElement as HTMLElement).textContent ?? document.activeElement.tagName : '',
      );
      seen.add(id);
    }
    expect(seen.size).toBeGreaterThanOrEqual(2);

    // Background is inert while open (useModal invariant).
    await expect(page.locator('.browser-panes')).toHaveAttribute('inert', '');

    // Escape closes without creating anything.
    await page.keyboard.press('Escape');
    await expect(dialog.getByText('New folder')).toHaveCount(0);
    const mkdirs = await page.evaluate(() =>
      window.__e2e!.calls.filter((c) => c.cmd === 'browser_mkdir').length,
    );
    expect(mkdirs).toBe(0);

    // A valid name creates the folder and reloads the listing.
    await page.keyboard.press('n');
    await dialog.getByPlaceholder('Folder name').fill('docs-new');
    await dialog.getByRole('button', { name: 'Create' }).click();
    await expect(pane(page, 'left').getByText('docs-new')).toBeVisible();
  });
});

test.describe('browser copy queue', () => {
  test('collision → failed row with Replace → consented replace succeeds', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);

    // Right pane → studio-mac (its root already contains notes.txt).
    await pickMachine(page, 'right', 'studio-mac');
    await expect(pane(page, 'right').locator('.machine-label')).toHaveText('studio-mac');
    await expect(pane(page, 'right').getByText('music')).toBeVisible();

    // Select local notes.txt and copy left → right.
    await pane(page, 'left').locator('.pane-row[data-name="notes.txt"]').click();
    await focusList(page, 'left');
    await page.keyboard.press('c');

    // A queue row appears and reaches the failed/exists state.
    const row = page.getByTestId('queue-row-1');
    await expect(row).toBeVisible();
    await expect(row).toHaveAttribute('data-state', 'failed', { timeout: 5000 });
    await expect(row).toContainText('already exist');

    // Replace offer → confirm dialog → consented re-enqueue.
    await row.getByRole('button', { name: 'Replace' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog.getByText('Replace existing items?')).toBeVisible();
    await dialog.getByRole('button', { name: 'Replace' }).click();

    // Second job runs to done; the first row stays failed until dismissed.
    const row2 = page.getByTestId('queue-row-2');
    await expect(row2).toHaveAttribute('data-state', 'done', { timeout: 5000 });

    // The wire proves consent semantics: first copy replace=false, second true.
    const copies = await page.evaluate(() =>
      window.__e2e!.calls.filter((c) => c.cmd === 'browser_copy').map((c) => c.args),
    );
    expect(copies).toHaveLength(2);
    expect((copies[0] as { job: { replace: boolean } }).job.replace).toBe(false);
    expect((copies[1] as { job: { replace: boolean } }).job.replace).toBe(true);

    // The overwrite landed in the mock FS (1024 = local notes.txt size).
    const size = await page.evaluate(() => {
      const fs = window.__e2e!.browserFsNow('studio-mac') as {
        children: Record<string, { size?: number }>;
      };
      return fs.children['notes.txt'].size;
    });
    expect(size).toBe(120);
  });

  test('cancel stops a running job and the row shows cancelled', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    // slowCopy=1 stretches the simulated transfer so Cancel always lands
    // while the job is still running (deterministic, no race).
    await openFilesView(page, 'slowCopy=1');
    await pickMachine(page, 'right', 'studio-mac');
    // Copy photo.jpg (no collision) then cancel mid-run.
    await pane(page, 'left').locator('.pane-row[data-name="photo.jpg"]').click();
    await focusList(page, 'left');
    await page.keyboard.press('c');
    const row = page.getByTestId('queue-row-1');
    await expect(row).toBeVisible();
    await row.getByRole('button', { name: 'Cancel' }).click();
    await expect(row).toHaveAttribute('data-state', 'cancelled', { timeout: 5000 });
    // Dismiss removes the terminal row.
    await row.getByRole('button', { name: 'Dismiss' }).click();
    await expect(row).toHaveCount(0);
  });
});

test.describe('browser copy scope', () => {
  test('remote→remote copy streams through the app (M2a: B5 refusal lifted)', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    // Put BOTH panes on DIFFERENT remote machines — the M1 mirror refusal is
    // gone; the copy must enqueue and land in the destination's mock FS.
    await pickMachine(page, 'left', 'studio-mac');
    await pickMachine(page, 'right', 'linux-box');
    await expect(pane(page, 'left').locator('.machine-label')).toHaveText('studio-mac');
    await expect(pane(page, 'right').locator('.machine-label')).toHaveText('linux-box');
    await expect(pane(page, 'right').getByText('shared')).toBeVisible();

    // Select studio-mac:/notes.txt and copy left → right (remote → remote).
    await pane(page, 'left').locator('.pane-row[data-name="notes.txt"]').click();
    await focusList(page, 'left');
    await page.keyboard.press('c');

    // The job runs to done — no refusal notice, no local hop.
    const row = page.getByTestId('queue-row-1');
    await expect(row).toBeVisible();
    await expect(row).toHaveAttribute('data-state', 'done', { timeout: 5000 });

    // The wire carries BOTH remote targets.
    const copies = await page.evaluate(() =>
      window.__e2e!.calls.filter((c) => c.cmd === 'browser_copy').map((c) => c.args),
    );
    expect(copies).toHaveLength(1);
    const job = (copies[0] as { job: Record<string, unknown> }).job;
    expect(job.srcTarget).toBe('studio-mac');
    expect(job.srcDir).toBe('/');
    expect(job.dstTarget).toBe('linux-box');
    expect(job.dstDir).toBe('/');
    expect(job.names).toEqual(['notes.txt']);

    // The bytes landed on the OTHER remote (size 999 = studio-mac's copy).
    const size = await page.evaluate(() => {
      const fs = window.__e2e!.browserFsNow('linux-box') as {
        children: Record<string, { size?: number }>;
      };
      return fs.children['notes.txt']?.size;
    });
    expect(size).toBe(999);

    // Reloading the destination pane SHOWS the copied file. (Click a row
    // first — mousedown is what flips the ACTIVE pane; DOM focus alone
    // doesn't, and "r" refreshes the active pane.)
    await pane(page, 'right').locator('.pane-row[data-name="shared"]').click();
    await focusList(page, 'right');
    await page.keyboard.press('r');
    await expect(pane(page, 'right').getByText('notes.txt')).toBeVisible();
  });

  test('same folder on one machine is still refused before any IPC', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    // Both panes on the SAME remote folder: nothing to stream, refused in the
    // UI (the server preflight keeps the same-host-two-account refusal).
    await pickMachine(page, 'left', 'studio-mac');
    await pickMachine(page, 'right', 'studio-mac');
    await pane(page, 'left').locator('.pane-row[data-name="notes.txt"]').click();
    await focusList(page, 'left');
    await page.keyboard.press('c');
    await expect(page.locator('.browser-status')).toContainText('same folder');
    const copies = await page.evaluate(
      () => window.__e2e!.calls.filter((c) => c.cmd === 'browser_copy').length,
    );
    expect(copies).toBe(0);
  });
});

test.describe('browser M2a parity', () => {
  test('= mirrors the active pane onto the other pane', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    await pickMachine(page, 'left', 'studio-mac');
    await expect(pane(page, 'left').getByText('music')).toBeVisible();

    // Left is active (studio-mac); right is still local. "=" mirrors LEFT→RIGHT.
    await focusList(page, 'left');
    await page.keyboard.press('=');
    await expect(pane(page, 'right').locator('.machine-label')).toHaveText('studio-mac');
    await expect(pane(page, 'right').getByText('music')).toBeVisible();
    // The active pane did not move.
    await expect(pane(page, 'left').locator('.machine-label')).toHaveText('studio-mac');
  });

  test('g/G jump to top/bottom; h goes up; l opens', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    await focusList(page, 'left');
    // Rows: Documents (dir), notes.txt, photo.jpg — cursor starts on row 0.
    const rows = pane(page, 'left').locator('.pane-row');
    await page.keyboard.press('G');
    await expect(rows.nth(2)).toHaveClass(/cursor/);
    await page.keyboard.press('g');
    await expect(rows.nth(0)).toHaveClass(/cursor/);
    // l opens the folder under the cursor (Documents).
    await page.keyboard.press('l');
    await expect(pane(page, 'left').locator('.path-display')).toHaveText('/Documents');
    // h climbs back to the parent.
    await page.keyboard.press('h');
    await expect(pane(page, 'left').locator('.path-display')).toHaveText('/');
  });

  test('? opens the help overlay (F1 too), Esc closes it', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    await focusList(page, 'left');
    await page.keyboard.press('?');
    const help = page.getByTestId('help-dialog');
    await expect(help).toBeVisible();
    await expect(help.getByText('Keyboard shortcuts')).toBeVisible();
    // A few real bindings are listed (truthfulness is pinned by vitest).
    await expect(help.locator('kbd', { hasText: 'j / ↓' })).toBeVisible();
    await expect(help.locator('kbd', { hasText: '=' })).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(help).toHaveCount(0);
    await page.keyboard.press('F1');
    await expect(help).toBeVisible();
  });

  test('Known hosts dialog lists pins; Forget wires to browser_forget_host_key', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    await page.getByTestId('known-hosts-button').click();
    const dialog = page.getByTestId('known-hosts-dialog');
    await expect(dialog).toBeVisible();
    const rows = dialog.getByTestId('known-host-row');
    await expect(rows).toHaveCount(2);
    await expect(rows.nth(0)).toContainText('studio-mac');
    await expect(rows.nth(0)).toContainText('Tailscale SSH');
    await expect(rows.nth(0)).toContainText('SHA256:WnFigd6vxW1unbyFJHKepROv0zUUHGzEQZiaKA2ez/4');
    // The unparseable pin shows the placeholder, never an invented fingerprint.
    await expect(rows.nth(1)).toContainText('—');

    await dialog
      .getByRole('button', { name: /Forget the Tailscale SSH key for studio-mac/i })
      .click();
    await expect(rows).toHaveCount(1);
    const forgets = await page.evaluate(() =>
      window.__e2e!.calls.filter((c) => c.cmd === 'browser_forget_host_key').map((c) => c.args),
    );
    expect(forgets).toEqual([{ host: 'studio-mac', flavor: 'tailscale-ssh' }]);
    const pins = await page.evaluate(() => window.__e2e!.browserPinsNow());
    expect(pins).toEqual([{ host: 'linux-box', flavor: 'openssh', fingerprint: '' }]);
  });

  test('empty pin list shows the empty-state hint', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page, 'pins=0');
    await page.getByTestId('known-hosts-button').click();
    const dialog = page.getByTestId('known-hosts-dialog');
    await expect(dialog.getByTestId('known-hosts-empty')).toBeVisible();
  });

  test('last-remote + saved account restore on load (restart memory)', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page, 'lastHost=studio-mac&savedUser=studio-mac:alice');
    // The right pane seeds from the persisted last-remote on config load.
    await expect(pane(page, 'right').locator('.machine-label')).toHaveText('studio-mac', {
      timeout: 5000,
    });
    await expect(pane(page, 'right').getByText('music')).toBeVisible();
    // The persisted account rides along as asUser on the listing call…
    const ls = await page.evaluate(() =>
      window.__e2e!.calls.filter((c) => c.cmd === 'browser_ls').map((c) => c.args),
    );
    expect(
      ls.some((a) => {
        const args = a as { target?: string; asUser?: string | null };
        return args.target === 'studio-mac' && args.asUser === 'alice';
      }),
    ).toBe(true);
    // …and is surfaced in the machine picker button.
    await expect(pane(page, 'right').locator('.machine-user').first()).toHaveText('alice@');
  });
});

test.describe('browser peer behaviors', () => {
  test('sidebar peer selection seeds the right pane', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    // The Taildrop sidebar lists the peer by display name (mock: Studio Mac).
    await page.getByText('Studio Mac').first().click();
    await expect(pane(page, 'right').locator('.machine-label')).toHaveText('studio-mac', {
      timeout: 5000,
    });
    await expect(pane(page, 'right')).toHaveAttribute('data-active', 'true');
  });

  test('windows peer: browse + pull only (write actions disabled with a note)', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    await pickMachine(page, 'right', 'winbox');
    await expect(pane(page, 'right').getByText('stuff')).toBeVisible();
    await expect(pane(page, 'right').locator('.pane-notice')).toContainText(
      'browse and pull only',
    );
    await expect(
      pane(page, 'right').getByRole('button', { name: 'New folder' }),
    ).toBeDisabled();
    await expect(pane(page, 'right').locator('.footer-ro')).toHaveText('read-only');
  });

  test('android/phone peers stay out of the machine picker', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);
    await pane(page, 'left').locator('.machine-picker-button').click();
    const menu = machineMenu(page, 'left');
    await expect(menu).toBeVisible();
    await expect(menu.getByText('pixel')).toHaveCount(0);
    await expect(menu.getByText('studio-mac')).toBeVisible();
  });

  test('machine menu is capped + scrolls by wheel; keyboard cursor stays in view; last peer selectable', async ({ page }) => {
    // Regression: the uncapped menu grew past the pane and .file-pane's
    // overflow:hidden clipped it, so peers past the pane edge were
    // unreachable on a large tailnet (shipped-build report).
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page, 'manyPeers=30');
    await pane(page, 'left').locator('.machine-picker-button').click();
    const menu = machineMenu(page, 'left');
    await expect(menu).toBeVisible();

    const metrics = await menu.evaluate((el) => ({
      scrollHeight: el.scrollHeight,
      clientHeight: el.clientHeight,
      overflowY: getComputedStyle(el).overflowY,
    }));
    expect(metrics.scrollHeight).toBeGreaterThan(metrics.clientHeight);
    expect(['auto', 'scroll']).toContain(metrics.overflowY);

    // Wheel over the menu scrolls the MENU (not the listing behind it).
    const before = await menu.evaluate((el) => el.scrollTop);
    await menu.hover();
    await page.mouse.wheel(0, 400);
    await expect
      .poll(() => menu.evaluate((el) => el.scrollTop))
      .toBeGreaterThan(before);

    // Every row is reachable: scroll to the bottom and select the last peer.
    await menu.evaluate((el) => {
      el.scrollTop = el.scrollHeight;
    });
    const last = menu.getByText('peer-29', { exact: true });
    await expect(last).toBeVisible();
    await last.click();
    await expect(pane(page, 'left').locator('.machine-label')).toHaveText('peer-29');

    // Keyboard: moving the cursor scrolls it back into view.
    await pane(page, 'left').locator('.machine-picker-button').click();
    const menu2 = machineMenu(page, 'left');
    await expect(menu2).toBeVisible();
    await menu2.evaluate((el) => {
      el.scrollTop = 0;
    });
    for (let i = 0; i < 20; i++) await page.keyboard.press('ArrowDown');
    await expect(menu2.locator('.machine-item.cursor')).toBeInViewport();
  });

  test('760×460 with tall copy queue: portaled machine menu stays inside viewport and reaches last host + Change user by pointer and keyboard (#26, #41)', async ({ page }) => {
    await page.setViewportSize({ width: 760, height: 460 });
    await openFilesView(page, 'manyPeers=30');
    await pickMachine(page, 'right', 'studio-mac');
    // Populate copy queue to shrink available pane height.
    await focusList(page, 'left');
    await page.keyboard.press('j'); // notes.txt -> collides with studio-mac/notes.txt
    await page.keyboard.press('c');
    await expect(page.locator('.browser-queue-row').first()).toBeVisible();

    const trigger = pane(page, 'right').locator('.machine-picker-button');
    await trigger.click();
    const popover = page.locator('.machine-popover[data-pane-id="right"]');
    const menu = machineMenu(page, 'right');
    await expect(popover).toBeVisible();
    await expect(menu).toBeFocused();

    // Popover must stay completely inside the 760×460 viewport (never clipped by .file-pane).
    const popBox = await popover.boundingBox();
    expect(popBox).toBeTruthy();
    expect(popBox!.y).toBeGreaterThanOrEqual(0);
    expect(popBox!.y + popBox!.height).toBeLessThanOrEqual(460);

    // Keyboard End jumps to the final host and keeps it in view; Tab reaches Change user….
    await page.keyboard.press('End');
    await expect(menu.locator('.machine-item.cursor')).toContainText('peer-29');
    await expect(menu.locator('.machine-item.cursor')).toBeInViewport();
    await page.keyboard.press('Tab');
    const changeUserBtn = popover.getByRole('button', { name: 'Change user…' });
    await expect(changeUserBtn).toBeFocused();
    await expect(changeUserBtn).toBeInViewport();

    // Pointer click on the final host works cleanly.
    await menu.getByText('peer-29', { exact: true }).click();
    await expect(pane(page, 'right').locator('.machine-label')).toHaveText('peer-29');
  });

  test('auth failure shows the error pane with Change user + Retry', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page, 'browserFailAuth=1');
    await pickMachine(page, 'right', 'studio-mac');
    const err = pane(page, 'right').locator('.pane-error');
    await expect(err).toHaveAttribute('data-kind', 'auth');
    await expect(err).toContainText('Sign-in refused');
    await expect(err.getByRole('button', { name: 'Change user' })).toBeVisible();
    await expect(err.getByRole('button', { name: 'Retry' })).toBeVisible();
  });

  test('u4_audit_error_pane_ui: remote timeout hides false read-only banner/badge, themes Retry button, and keeps footer unclipped at compact viewport', async ({ page }) => {
    await page.setViewportSize({ width: 760, height: 420 });
    await openFilesView(page, 'browserFailLongTimeout=1');
    await pickMachine(page, 'right', 'studio-mac');

    const rightPane = pane(page, 'right');
    const err = rightPane.locator('.pane-error');
    await expect(err).toBeVisible();
    await expect(err).toHaveAttribute('data-kind', 'unreachable');
    await expect(err).toContainText('timed out waiting for the server');

    // 1. No false write-capability banner or read-only badge on remote error.
    await expect(rightPane.locator('.pane-notice')).toHaveCount(0);
    await expect(rightPane.getByText(/Remote writes unavailable/i)).toHaveCount(0);
    await expect(rightPane.locator('.footer-ro')).toHaveCount(0);

    // 2. Retry button uses the dark theme primary accent styling (never default browser white/gray).
    const retryBtn = err.getByRole('button', { name: 'Retry' });
    await expect(retryBtn).toBeVisible();
    const retryStyle = await retryBtn.evaluate((el) => {
      const s = getComputedStyle(el);
      return {
        bg: s.backgroundColor,
        color: s.color,
        paddingLeft: parseFloat(s.paddingLeft),
      };
    });
    expect(retryStyle.bg).not.toBe('rgb(255, 255, 255)');
    expect(retryStyle.bg).not.toBe('rgb(239, 239, 239)');
    expect(retryStyle.bg).not.toBe('rgba(0, 0, 0, 0)');
    expect(retryStyle.color).toBe('rgb(255, 255, 255)');
    expect(retryStyle.paddingLeft).toBeGreaterThanOrEqual(12);

    // 3. Compact viewport with long error: .pane-error scrolls internally and .pane-footer + buttons stay fully inside .file-pane.
    const errOverflow = await err.evaluate((el) => getComputedStyle(el).overflowY);
    expect(errOverflow).toBe('auto');

    const paneBox = await rightPane.boundingBox();
    const footerBox = await rightPane.locator('.pane-footer').boundingBox();
    const newFolderBox = await rightPane.getByRole('button', { name: 'New folder' }).boundingBox();
    expect(paneBox).toBeTruthy();
    expect(footerBox).toBeTruthy();
    expect(newFolderBox).toBeTruthy();
    expect(footerBox!.y + footerBox!.height).toBeLessThanOrEqual(paneBox!.y + paneBox!.height + 1);
    expect(newFolderBox!.y + newFolderBox!.height).toBeLessThanOrEqual(paneBox!.y + paneBox!.height + 1);
  });

  test('audit fixes (#48, #51, #68): MachinePicker outside click activates other pane, ConfirmDialog ignores modifier+y, path wraps in LTR bdi', async ({ page }) => {
    await page.setViewportSize({ width: 1180, height: 740 });
    await openFilesView(page);

    // #68: displayed path is wrapped in <bdi dir="ltr"> so leading '/' stays on the left.
    const pathBdi = pane(page, 'left').locator('.path-display bdi');
    await expect(pathBdi).toHaveAttribute('dir', 'ltr');
    await expect(pathBdi).toHaveText('/');

    // #48: opening Left's MachinePicker and clicking Right pane closes picker and activates Right (no snap-back).
    await pane(page, 'left').locator('.machine-picker-button').click();
    await expect(machineMenu(page, 'left')).toBeVisible();
    await pane(page, 'right').locator('.pane-row[data-name="notes.txt"]').click();
    await expect(machineMenu(page, 'left')).toHaveCount(0);
    await expect(pane(page, 'right')).toHaveAttribute('data-active', 'true');
    await expect(pane(page, 'left')).toHaveAttribute('data-active', 'false');

    // #51: Ctrl+Y / Meta+Y in destructive Delete ConfirmDialog must NOT confirm deletion.
    await focusList(page, 'right');
    await page.keyboard.press('D');
    const dialog = page.getByRole('dialog');
    await expect(dialog).toBeVisible();
    await page.keyboard.press('Control+y');
    await page.keyboard.press('Meta+y');
    await expect(dialog).toBeVisible();
    const deletes = await page.evaluate(() =>
      window.__e2e!.calls.filter((c) => c.cmd === 'browser_delete').length,
    );
    expect(deletes).toBe(0);
    await page.keyboard.press('n');
    await expect(dialog).toHaveCount(0);
  });
});

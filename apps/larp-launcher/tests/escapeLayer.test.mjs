import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { createEscapeCoordinator, ESCAPE_PRIORITY } from "../src/lib/escapeLayer.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const launcherRoot = path.resolve(__dirname, "..");

function makeEvent(key = "Escape", defaultPrevented = false, extra = {}) {
  let prevented = defaultPrevented;
  let stopped = false;
  let immediateStopped = false;
  return {
    key,
    repeat: Boolean(extra.repeat),
    isComposing: Boolean(extra.isComposing),
    keyCode: extra.keyCode,
    get defaultPrevented() {
      return prevented;
    },
    get propagationStopped() {
      return stopped;
    },
    get immediatePropagationStopped() {
      return immediateStopped;
    },
    preventDefault() {
      prevented = true;
    },
    stopPropagation() {
      stopped = true;
    },
    stopImmediatePropagation() {
      immediateStopped = true;
    },
  };
}

function makeFakeTarget() {
  const listeners = new Map();
  return {
    addEventListener(type, fn, opts) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add({ fn, capture: opts === true || Boolean(opts?.capture) });
    },
    removeEventListener(type, fn) {
      const set = listeners.get(type);
      if (!set) return;
      for (const item of set) {
        if (item.fn === fn) set.delete(item);
      }
    },
    dispatchKeyDown(ev) {
      const set = listeners.get("keydown");
      if (!set) return;
      for (const item of [...set]) {
        item.fn(ev);
      }
    },
    listenerCount(type) {
      return listeners.get(type)?.size ?? 0;
    },
  };
}

test("Escape dismisses strictly one top-most layer per keypress across drawer, wizard, palette, and modal", () => {
  const target = makeFakeTarget();
  const coord = createEscapeCoordinator(target);
  const dismissed = [];

  let drawerOpen = true;
  let wizardOpen = true;
  let paletteOpen = true;
  let incidentOpen = true;

  let unregDrawer = () => {};
  let unregWizard = () => {};
  let unregPalette = () => {};
  let unregIncident = () => {};

  unregDrawer = coord.register(
    "graphics-inspector-drawer",
    () => {
      drawerOpen = false;
      dismissed.push("drawer");
      unregDrawer();
    },
    { priority: ESCAPE_PRIORITY.POPOVER },
  );

  unregWizard = coord.register(
    "setup-wizard",
    () => {
      wizardOpen = false;
      dismissed.push("wizard");
      unregWizard();
    },
    { priority: ESCAPE_PRIORITY.MODAL },
  );

  unregPalette = coord.register(
    "command-palette",
    () => {
      paletteOpen = false;
      dismissed.push("palette");
      unregPalette();
    },
    { priority: ESCAPE_PRIORITY.PALETTE },
  );

  unregIncident = coord.register(
    "incident-dialog",
    () => {
      incidentOpen = false;
      dismissed.push("incident");
      unregIncident();
    },
    { priority: ESCAPE_PRIORITY.DIALOG },
  );

  assert.equal(target.listenerCount("keydown"), 1);
  assert.equal(coord.topId(), "incident-dialog");

  // 1st Escape -> ONLY incident dialog closes.
  const e1 = makeEvent("Escape");
  target.dispatchKeyDown(e1);
  assert.equal(e1.defaultPrevented, true);
  assert.equal(e1.propagationStopped, true);
  assert.deepEqual(dismissed, ["incident"]);
  assert.equal(incidentOpen, false);
  assert.equal(paletteOpen, true);
  assert.equal(wizardOpen, true);
  assert.equal(drawerOpen, true);

  // 2nd Escape -> ONLY command palette closes.
  const e2 = makeEvent("Escape");
  target.dispatchKeyDown(e2);
  assert.deepEqual(dismissed, ["incident", "palette"]);
  assert.equal(paletteOpen, false);
  assert.equal(wizardOpen, true);
  assert.equal(drawerOpen, true);

  // 3rd Escape -> ONLY setup wizard closes.
  const e3 = makeEvent("Escape");
  target.dispatchKeyDown(e3);
  assert.deepEqual(dismissed, ["incident", "palette", "wizard"]);
  assert.equal(wizardOpen, false);
  assert.equal(drawerOpen, true);

  // 4th Escape -> ONLY inspector drawer closes; listener detaches cleanly.
  const e4 = makeEvent("Escape");
  target.dispatchKeyDown(e4);
  assert.deepEqual(dismissed, ["incident", "palette", "wizard", "drawer"]);
  assert.equal(drawerOpen, false);
  assert.equal(coord.size(), 0);
  assert.equal(target.listenerCount("keydown"), 0);
});

test("SetupWizard reopen re-registers cleanly and respects native file-picker guard + defaultPrevented", () => {
  const target = makeFakeTarget();
  const coord = createEscapeCoordinator(target);
  let wizardOpen = true;
  let nativePickerOpen = false;
  let dismissCount = 0;

  const openWizard = () => {
    wizardOpen = true;
    const unreg = coord.register(
      "setup-wizard",
      () => {
        wizardOpen = false;
        dismissCount += 1;
        unreg();
      },
      {
        priority: ESCAPE_PRIORITY.MODAL,
        enabled: () => !nativePickerOpen,
      },
    );
  };

  openWizard();

  // Already defaultPrevented event must not dismiss any layer.
  const preHandled = makeEvent("Escape", true);
  target.dispatchKeyDown(preHandled);
  assert.equal(wizardOpen, true);
  assert.equal(dismissCount, 0);

  // While native file picker is open, Escape must not close the wizard.
  nativePickerOpen = true;
  const duringPicker = makeEvent("Escape");
  target.dispatchKeyDown(duringPicker);
  assert.equal(duringPicker.defaultPrevented, false);
  assert.equal(wizardOpen, true);
  assert.equal(dismissCount, 0);

  // Once native picker closes, Escape dismisses the wizard.
  nativePickerOpen = false;
  const closeFirst = makeEvent("Escape");
  target.dispatchKeyDown(closeFirst);
  assert.equal(closeFirst.defaultPrevented, true);
  assert.equal(wizardOpen, false);
  assert.equal(dismissCount, 1);

  // Reopen the wizard and verify Escape dismisses it cleanly a second time.
  openWizard();
  assert.equal(wizardOpen, true);
  assert.equal(coord.topId(), "setup-wizard");
  const closeSecond = makeEvent("Escape");
  target.dispatchKeyDown(closeSecond);
  assert.equal(closeSecond.defaultPrevented, true);
  assert.equal(wizardOpen, false);
  assert.equal(dismissCount, 2);
});

test("Same-priority layers dismiss strictly in LIFO order and keybind capture preempts all modals", () => {
  const coord = createEscapeCoordinator();
  const order = [];

  const u1 = coord.register(
    "play-menu",
    () => {
      order.push("play-menu");
      u1();
    },
    { priority: ESCAPE_PRIORITY.POPOVER },
  );
  const u2 = coord.register(
    "warm-menu",
    () => {
      order.push("warm-menu");
      u2();
    },
    { priority: ESCAPE_PRIORITY.POPOVER },
  );
  const uCap = coord.register(
    "controls-capture",
    () => {
      order.push("controls-capture");
      uCap();
    },
    { priority: ESCAPE_PRIORITY.CAPTURE },
  );

  assert.equal(coord.handleKeyDown(makeEvent("Escape")), true);
  assert.deepEqual(order, ["controls-capture"]);
  assert.equal(coord.handleKeyDown(makeEvent("Escape")), true);
  assert.deepEqual(order, ["controls-capture", "warm-menu"]);
  assert.equal(coord.handleKeyDown(makeEvent("Escape")), true);
  assert.deepEqual(order, ["controls-capture", "warm-menu", "play-menu"]);
  assert.equal(coord.handleKeyDown(makeEvent("Escape")), false);
});

test("All launcher modal/popover/drawer/wizard components wire through useEscapeLayer", () => {
  const files = [
    "src/App.tsx",
    "src/components/CommandPalette.tsx",
    "src/pages/ControlsPage.tsx",
    "src/pages/PlayPage.tsx",
    "src/pages/GraphicsPage.tsx",
    "src/components/Saves.tsx",
    "src/components/SetupWizard.tsx",
    "src/components/IncidentDialog.tsx",
  ];
  for (const rel of files) {
    const src = fs.readFileSync(path.join(launcherRoot, rel), "utf8");
    assert.match(src, /useEscapeLayer\(/, `${rel} must register its Escape layer via useEscapeLayer`);
  }
});

test("Held Escape repeat prevents cascading dismissal while still preventing default", () => {
  const coord = createEscapeCoordinator();
  const dismissed = [];

  const uLower = coord.register(
    "lower-drawer",
    () => {
      dismissed.push("lower");
      uLower();
    },
    { priority: ESCAPE_PRIORITY.POPOVER },
  );
  const uTop = coord.register(
    "top-modal",
    () => {
      dismissed.push("top");
      uTop();
    },
    { priority: ESCAPE_PRIORITY.MODAL },
  );

  // Initial press closes top layer.
  const first = makeEvent("Escape");
  assert.equal(coord.handleKeyDown(first), true);
  assert.equal(first.defaultPrevented, true);
  assert.deepEqual(dismissed, ["top"]);

  // Auto-repeated Escape while key is held must be suppressed without popping lower layer.
  const rep = makeEvent("Escape", false, { repeat: true });
  assert.equal(coord.handleKeyDown(rep), false);
  assert.equal(rep.defaultPrevented, true);
  assert.equal(rep.propagationStopped, true);
  assert.equal(rep.immediatePropagationStopped, true);
  assert.deepEqual(dismissed, ["top"]);
  assert.equal(coord.topId(), "lower-drawer");
});

test("IME composition Escape (isComposing or keyCode 229) is ignored without preventDefault", () => {
  const coord = createEscapeCoordinator();
  let dismissed = 0;

  coord.register(
    "modal",
    () => {
      dismissed += 1;
    },
    { priority: ESCAPE_PRIORITY.MODAL },
  );

  const composing = makeEvent("Escape", false, { isComposing: true });
  assert.equal(coord.handleKeyDown(composing), false);
  assert.equal(composing.defaultPrevented, false);
  assert.equal(dismissed, 0);

  const imeKey = makeEvent("Escape", false, { keyCode: 229 });
  assert.equal(coord.handleKeyDown(imeKey), false);
  assert.equal(imeKey.defaultPrevented, false);
  assert.equal(dismissed, 0);
});

test("Blocked top layer consumes Escape without dismissing itself or falling through to lower layers", () => {
  const coord = createEscapeCoordinator();
  const dismissed = [];
  let topBlocked = true;

  const uLower = coord.register(
    "lower-drawer",
    () => {
      dismissed.push("lower");
      uLower();
    },
    { priority: ESCAPE_PRIORITY.POPOVER },
  );
  const uTop = coord.register(
    "setup-wizard",
    () => {
      dismissed.push("wizard");
      uTop();
    },
    {
      priority: ESCAPE_PRIORITY.MODAL,
      blocked: () => topBlocked,
    },
  );

  // While blocked, Escape is consumed (preventDefault + true) without closing top OR lower.
  const blockedEv = makeEvent("Escape");
  assert.equal(coord.handleKeyDown(blockedEv), true);
  assert.equal(blockedEv.defaultPrevented, true);
  assert.equal(blockedEv.propagationStopped, true);
  assert.equal(blockedEv.immediatePropagationStopped, true);
  assert.deepEqual(dismissed, []);
  assert.equal(coord.dismissTop(), false);
  assert.deepEqual(dismissed, []);

  // Once unblocked, Escape closes top first, then lower on the next press.
  topBlocked = false;
  const unblockEv = makeEvent("Escape");
  assert.equal(coord.handleKeyDown(unblockEv), true);
  assert.deepEqual(dismissed, ["wizard"]);

  const nextEv = makeEvent("Escape");
  assert.equal(coord.handleKeyDown(nextEv), true);
  assert.deepEqual(dismissed, ["wizard", "lower"]);
});

import { useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, MousePointerClick } from "lucide-react";
import { useLauncher } from "../context";
import { errText, humanizeKey } from "../lib/format";
import { ESCAPE_PRIORITY } from "../lib/escapeLayer";
import { useEscapeLayer } from "../lib/useEscapeLayer";
import type { UiKey } from "../lib/i18n";
import { Card, Modal, RowShell, SegmentedControl, StartControl } from "../components/ui";

type BindContext = "on-foot" | "right-stick" | "driving" | "aircraft";

interface BindingAction {
  /** Canonical controls.ini key read/written by `crates/larp-hle/src/modules/gameinput/mouse.rs`. */
  key: string;
  /** Optional aliases accepted by `mouse.rs::build_bindings` (for display/tooltip). */
  aliases?: string[];
  /** Exact lookup priority order in `mouse.rs::build_bindings`. */
  readOrder: string[];
  labelKey: UiKey;
  padButton: string;
  context: BindContext;
  modernDef: string;
  classicDef: string;
}

const CONTEXT_META: Record<BindContext, { titleKey: UiKey; subtitleKey: UiKey }> = {
  "on-foot": {
    titleKey: "controls.ctxOnFootTitle",
    subtitleKey: "controls.ctxOnFootSub",
  },
  "right-stick": {
    titleKey: "controls.ctxRightStickTitle",
    subtitleKey: "controls.ctxRightStickSub",
  },
  driving: {
    titleKey: "controls.ctxDrivingTitle",
    subtitleKey: "controls.ctxDrivingSub",
  },
  aircraft: {
    titleKey: "controls.ctxAircraftTitle",
    subtitleKey: "controls.ctxAircraftSub",
  },
};

/**
 * Engine-verified `controls.ini` bindings (`crates/larp-hle/src/modules/gameinput/mouse.rs`).
 * Note: Legacy INI keys `sprint`/`jump`/`reload`/`crouch` map to Xbox pad buttons A/X/B/LS
 * (`push_bind(&["a", "sprint"], A)`, `push_bind(&["x", "jump"], X)`, `push_bind(&["ls", "crouch"], LS)`).
 */
const BINDINGS: BindingAction[] = [
  { key: "move_up", aliases: ["moveup"], readOrder: ["moveup", "move_up"], labelKey: "controls.bind.move_up", padButton: "LS Up", context: "on-foot", modernDef: "W", classicDef: "W" },
  { key: "move_down", aliases: ["movedown"], readOrder: ["movedown", "move_down"], labelKey: "controls.bind.move_down", padButton: "LS Down", context: "on-foot", modernDef: "S", classicDef: "S" },
  { key: "move_left", aliases: ["moveleft"], readOrder: ["moveleft", "move_left"], labelKey: "controls.bind.move_left", padButton: "LS Left", context: "on-foot", modernDef: "A", classicDef: "A" },
  { key: "move_right", aliases: ["moveright"], readOrder: ["moveright", "move_right"], labelKey: "controls.bind.move_right", padButton: "LS Right", context: "on-foot", modernDef: "D", classicDef: "D" },
  { key: "sprint", aliases: ["a"], readOrder: ["a", "sprint"], labelKey: "controls.bind.sprint", padButton: "Xbox A", context: "on-foot", modernDef: "Shift", classicDef: "Space" },
  { key: "jump", aliases: ["x"], readOrder: ["x", "jump"], labelKey: "controls.bind.jump", padButton: "Xbox X", context: "on-foot", modernDef: "Space", classicDef: "B" },
  { key: "reload", aliases: ["b"], readOrder: ["b", "reload"], labelKey: "controls.bind.reload", padButton: "Xbox B", context: "on-foot", modernDef: "R", classicDef: "Ctrl" },
  { key: "enter_vehicle", aliases: ["y"], readOrder: ["y", "enter_vehicle"], labelKey: "controls.bind.enter_vehicle", padButton: "Xbox Y", context: "on-foot", modernDef: "F", classicDef: "F, E" },
  { key: "interact", readOrder: ["interact"], labelKey: "controls.bind.interact", padButton: "D-pad Right", context: "on-foot", modernDef: "E", classicDef: "none" },
  { key: "weapon_wheel", aliases: ["lb"], readOrder: ["lb", "weapon_wheel"], labelKey: "controls.bind.weapon_wheel", padButton: "Xbox LB", context: "on-foot", modernDef: "Tab", classicDef: "Tab" },
  { key: "cover", aliases: ["rb"], readOrder: ["rb", "cover"], labelKey: "controls.bind.cover", padButton: "Xbox RB", context: "on-foot", modernDef: "Q", classicDef: "Q, Mouse3" },
  { key: "crouch", aliases: ["ls"], readOrder: ["ls", "crouch"], labelKey: "controls.bind.crouch", padButton: "Xbox LS", context: "on-foot", modernDef: "Ctrl", classicDef: "Shift" },
  { key: "look_behind", aliases: ["rs"], readOrder: ["rs", "look_behind"], labelKey: "controls.bind.look_behind", padButton: "Xbox RS", context: "on-foot", modernDef: "C", classicDef: "C" },
  { key: "focus", readOrder: ["focus"], labelKey: "controls.bind.focus", padButton: "LS + RS", context: "on-foot", modernDef: "CapsLock", classicDef: "CapsLock" },
  { key: "menu", aliases: ["start"], readOrder: ["menu", "start"], labelKey: "controls.bind.menu", padButton: "Start", context: "on-foot", modernDef: "Esc", classicDef: "Esc" },
  { key: "view", aliases: ["back", "select"], readOrder: ["view", "back", "select"], labelKey: "controls.bind.view", padButton: "Back", context: "on-foot", modernDef: "V", classicDef: "V, M" },
  { key: "dpad_up", aliases: ["dpadup"], readOrder: ["dpadup", "dpad_up"], labelKey: "controls.bind.dpad_up", padButton: "D-pad Up", context: "on-foot", modernDef: "Up", classicDef: "Up, T" },
  { key: "dpad_down", aliases: ["dpaddown"], readOrder: ["dpaddown", "dpad_down"], labelKey: "controls.bind.dpad_down", padButton: "D-pad Down", context: "on-foot", modernDef: "Down", classicDef: "Down" },
  { key: "dpad_left", aliases: ["dpadleft"], readOrder: ["dpadleft", "dpad_left"], labelKey: "controls.bind.dpad_left", padButton: "D-pad Left", context: "on-foot", modernDef: "Left", classicDef: "Left" },
  { key: "dpad_right", aliases: ["dpadright"], readOrder: ["dpadright", "dpad_right"], labelKey: "controls.bind.dpad_right", padButton: "D-pad Right", context: "on-foot", modernDef: "Right", classicDef: "Right" },
  { key: "shoot_key", aliases: ["rt"], readOrder: ["rt", "shoot_key"], labelKey: "controls.bind.shoot_key", padButton: "Xbox RT", context: "on-foot", modernDef: "X", classicDef: "X" },
  { key: "aim_key", aliases: ["lt"], readOrder: ["lt", "aim_key"], labelKey: "controls.bind.aim_key", padButton: "Xbox LT", context: "on-foot", modernDef: "Z", classicDef: "Z" },
  { key: "walk", readOrder: ["walk"], labelKey: "controls.bind.walk", padButton: "Slow walk", context: "on-foot", modernDef: "none", classicDef: "G" },
  { key: "right_stick_mouse", aliases: ["rightstickmouse"], readOrder: ["rightstickmouse", "right_stick_mouse"], labelKey: "controls.bind.right_stick_mouse", padButton: "Mouse -> RS", context: "right-stick", modernDef: "Alt", classicDef: "Alt" },
  { key: "right_stick_up", aliases: ["rightstickup"], readOrder: ["rightstickup", "right_stick_up"], labelKey: "controls.bind.right_stick_up", padButton: "RS Up", context: "right-stick", modernDef: "I", classicDef: "I" },
  { key: "right_stick_down", aliases: ["rightstickdown"], readOrder: ["rightstickdown", "right_stick_down"], labelKey: "controls.bind.right_stick_down", padButton: "RS Down", context: "right-stick", modernDef: "K", classicDef: "K" },
  { key: "right_stick_left", aliases: ["rightstickleft"], readOrder: ["rightstickleft", "right_stick_left"], labelKey: "controls.bind.right_stick_left", padButton: "RS Left", context: "right-stick", modernDef: "J", classicDef: "J" },
  { key: "right_stick_right", aliases: ["rightstickright"], readOrder: ["rightstickright", "right_stick_right"], labelKey: "controls.bind.right_stick_right", padButton: "RS Right", context: "right-stick", modernDef: "L", classicDef: "L" },
  { key: "handbrake", readOrder: ["handbrake"], labelKey: "controls.bind.handbrake", padButton: "Vehicle A", context: "driving", modernDef: "Space", classicDef: "Space" },
  { key: "horn", readOrder: ["horn"], labelKey: "controls.bind.horn", padButton: "Vehicle LS", context: "driving", modernDef: "none", classicDef: "G" },
  { key: "radio_wheel", readOrder: ["radio_wheel"], labelKey: "controls.bind.radio_wheel", padButton: "Vehicle D-pad Left", context: "driving", modernDef: "none", classicDef: "Q" },
  { key: "headlights", readOrder: ["headlights"], labelKey: "controls.bind.headlights", padButton: "Vehicle X", context: "driving", modernDef: "none", classicDef: "H" },
  { key: "flight_throttle_up", aliases: ["flightthrottleup"], readOrder: ["flight_throttle_up", "flightthrottleup"], labelKey: "controls.bind.flight_throttle_up", padButton: "Pilot RT", context: "aircraft", modernDef: "none", classicDef: "W, NumAdd" },
  { key: "flight_throttle_down", aliases: ["flightthrottledown"], readOrder: ["flight_throttle_down", "flightthrottledown"], labelKey: "controls.bind.flight_throttle_down", padButton: "Pilot LT", context: "aircraft", modernDef: "none", classicDef: "S, NumSubtract" },
  { key: "flight_yaw_left", aliases: ["flightyawleft"], readOrder: ["flight_yaw_left", "flightyawleft"], labelKey: "controls.bind.flight_yaw_left", padButton: "Pilot X", context: "aircraft", modernDef: "none", classicDef: "A, Num7" },
  { key: "flight_yaw_right", aliases: ["flightyawright"], readOrder: ["flight_yaw_right", "flightyawright"], labelKey: "controls.bind.flight_yaw_right", padButton: "Pilot B", context: "aircraft", modernDef: "none", classicDef: "D, Num9" },
  { key: "flight_pitch_down", aliases: ["flightpitchdown"], readOrder: ["flight_pitch_down", "flightpitchdown"], labelKey: "controls.bind.flight_pitch_down", padButton: "Pilot LS Up", context: "aircraft", modernDef: "none", classicDef: "Num8, I" },
  { key: "flight_pitch_up", aliases: ["flightpitchup"], readOrder: ["flight_pitch_up", "flightpitchup"], labelKey: "controls.bind.flight_pitch_up", padButton: "Pilot LS Down", context: "aircraft", modernDef: "none", classicDef: "Num5, K" },
  { key: "flight_roll_left", aliases: ["flightrollleft"], readOrder: ["flight_roll_left", "flightrollleft"], labelKey: "controls.bind.flight_roll_left", padButton: "Pilot LS Left", context: "aircraft", modernDef: "none", classicDef: "Num4, J" },
  { key: "flight_roll_right", aliases: ["flightrollright"], readOrder: ["flight_roll_right", "flightrollright"], labelKey: "controls.bind.flight_roll_right", padButton: "Pilot LS Right", context: "aircraft", modernDef: "none", classicDef: "Num6, L" },
  { key: "flight_fire", aliases: ["flightfire"], readOrder: ["flight_fire", "flightfire"], labelKey: "controls.bind.flight_fire", padButton: "Pilot RB", context: "aircraft", modernDef: "none", classicDef: "Space, Num0" },
  { key: "flight_gear", aliases: ["flightgear"], readOrder: ["flight_gear", "flightgear"], labelKey: "controls.bind.flight_gear", padButton: "Pilot LS", context: "aircraft", modernDef: "none", classicDef: "G" },
];

const RESERVED_ENGINE_HOTKEY_KEYS: Record<string, UiKey> = {
  F7: "controls.reservedF7",
  F9: "controls.reservedF9",
  F10: "controls.reservedF10",
  F12: "controls.reservedF12",
};

/** DOM `MouseEvent.button` (0=LMB, 1=Middle, 2=RMB, 3=X1, 4=X2) -> `mouse.rs` tokens. */
const DOM_MOUSE_BUTTONS = ["Mouse1", "Mouse3", "Mouse2", "Mouse4", "Mouse5"] as const;

const NUMERIC_SCALARS: {
  key: string;
  labelKey: UiKey;
  hintKey: UiKey;
  min: number;
  max: number;
  def: number;
}[] = [
  { key: "ads_sensitivity", labelKey: "controls.adsSensLabel", hintKey: "controls.adsSensHint", min: 0.1, max: 2.0, def: 1.0 },
  { key: "walk_scale", labelKey: "controls.walkScaleLabel", hintKey: "controls.walkScaleHint", min: 0.1, max: 0.95, def: 0.4 },
  { key: "stick_drag_range", labelKey: "controls.stickDragLabel", hintKey: "controls.stickDragHint", min: 50, max: 5000, def: 400 },
];

const TOKEN_SYNONYMS: Record<string, string> = {
  lmb: "mouse1",
  leftmouse: "mouse1",
  rmb: "mouse2",
  rightmouse: "mouse2",
  mmb: "mouse3",
  xbutton1: "mouse4",
  xbutton2: "mouse5",
  spacebar: "space",
  control: "ctrl",
  menu: "alt",
  return: "enter",
  escape: "esc",
  back: "backspace",
  arrow_up: "up",
  arrow_down: "down",
  arrow_left: "left",
  arrow_right: "right",
  caps: "capslock",
  ins: "insert",
  del: "delete",
  pgup: "pageup",
  pgdn: "pagedown",
  numpad0: "num0",
  numpad1: "num1",
  numpad2: "num2",
  numpad3: "num3",
  numpad4: "num4",
  numpad5: "num5",
  numpad6: "num6",
  numpad7: "num7",
  numpad8: "num8",
  numpad9: "num9",
  numpadmultiply: "nummultiply",
  "num*": "nummultiply",
  numpadadd: "numadd",
  numplus: "numadd",
  "num+": "numadd",
  numpadsubtract: "numsubtract",
  numminus: "numsubtract",
  "num-": "numsubtract",
  numpaddecimal: "num.",
  numdecimal: "num.",
  numpaddivide: "numdivide",
  "num/": "numdivide",
  "-": "minus",
  plus: "equals",
  "=": "equals",
  ",": "comma",
  dot: "period",
  ".": "period",
  "/": "slash",
  ";": "semicolon",
  lbracket: "[",
  rbracket: "]",
  "\\": "backslash",
  tilde: "grave",
  "`": "grave",
  "'": "quote",
};

const VALID_NAMED_TOKENS = new Set([
  "mouse1", "mouse2", "mouse3", "mouse4", "mouse5",
  "space", "shift", "lshift", "left_shift", "leftshift", "rshift", "right_shift", "rightshift",
  "ctrl", "lctrl", "lcontrol", "left_ctrl", "leftctrl", "rctrl", "rcontrol", "right_ctrl", "rightctrl",
  "alt", "lalt", "lmenu", "left_alt", "leftalt", "ralt", "rmenu", "right_alt", "rightalt",
  "tab", "enter", "esc", "backspace", "up", "down", "left", "right",
  "capslock", "insert", "delete", "home", "end", "pageup", "pagedown",
  "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
  "num0", "num1", "num2", "num3", "num4", "num5", "num6", "num7", "num8", "num9",
  "nummultiply", "numadd", "numsubtract", "num.", "numdivide",
  "minus", "equals", "comma", "period", "slash", "semicolon", "[", "]", "backslash", "grave", "quote",
  ...Object.keys(TOKEN_SYNONYMS),
]);

function normalizeToken(raw: string): string | null {
  const s = raw.trim().toLowerCase();
  if (!s) return null;
  if (/^[a-z0-9]$/.test(s)) return s;
  if (/^0x[0-9a-f]{1,2}$/.test(s)) return s;
  if (!VALID_NAMED_TOKENS.has(s)) return null;
  return TOKEN_SYNONYMS[s] ?? s;
}

function isValidBindingEntry(raw: string | undefined): boolean {
  if (raw === undefined) return false;
  const trimmed = raw.trim().toLowerCase();
  if (!trimmed) return false;
  if (trimmed === "none" || trimmed === "unbound") return true;
  return trimmed.split(",").some((part) => normalizeToken(part) !== null);
}

function codeToBinding(e: KeyboardEvent): string | null {
  const code = e.code;
  if (code.startsWith("Key") && /^Key[A-Z]$/.test(code)) return code.slice(3);
  if (code.startsWith("Digit") && /^Digit[0-9]$/.test(code)) return code.slice(5);
  if (code.startsWith("Numpad")) {
    const rest = code.slice(6);
    if (/^\d$/.test(rest)) return `Num${rest}`;
    if (rest === "Add") return "NumAdd";
    if (rest === "Subtract") return "NumSubtract";
    if (rest === "Multiply") return "NumMultiply";
    if (rest === "Divide") return "NumDivide";
    if (rest === "Decimal") return "Num.";
    if (rest === "Enter") return "Enter";
    return null;
  }
  const map: Record<string, string> = {
    Space: "Space",
    ShiftLeft: "Shift",
    ShiftRight: "Shift",
    ControlLeft: "Ctrl",
    ControlRight: "Ctrl",
    AltLeft: "Alt",
    AltRight: "Alt",
    Tab: "Tab",
    Enter: "Enter",
    NumpadEnter: "Enter",
    CapsLock: "CapsLock",
    ArrowUp: "Up",
    ArrowDown: "Down",
    ArrowLeft: "Left",
    ArrowRight: "Right",
    Insert: "Insert",
    Delete: "Delete",
    Home: "Home",
    End: "End",
    PageUp: "PageUp",
    PageDown: "PageDown",
    Minus: "Minus",
    Equal: "Equals",
    Comma: "Comma",
    Period: "Period",
    Slash: "Slash",
    Semicolon: "Semicolon",
    BracketLeft: "[",
    BracketRight: "]",
    Backslash: "Backslash",
    Backquote: "Grave",
    Quote: "Quote",
  };
  if (map[code]) return map[code];
  if (/^F([1-9]|1[0-2])$/.test(code)) return code;
  if (e.key && /^[A-Za-z0-9]$/.test(e.key)) return e.key.toUpperCase();
  return null;
}

function splitTokens(raw: string): string[] {
  const out: string[] = [];
  for (const part of raw.split(",")) {
    const norm = normalizeToken(part);
    if (norm && !out.includes(norm)) out.push(norm);
  }
  return out;
}

function isBoolOn(val: string | undefined): boolean {
  const s = (val ?? "0").trim().toLowerCase();
  return s === "1" || s === "true" || s === "on";
}

function toTitleCaseBinding(rawKey: string, translated: string): string {
  // Always ensure flight_* and right_stick_* bindings display clean Title Case
  if (rawKey.startsWith("flight_") || rawKey.startsWith("right_stick_")) {
    const base = translated.includes("_") ? rawKey.replace(/^flight_/, "").replace(/^right_stick_/, "Right Stick ") : translated;
    return base
      .replaceAll("_", " ")
      .replace(/\b([a-z])/g, (m) => m.toUpperCase());
  }
  return translated;
}

export default function ControlsPage() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [capturing, setCapturing] = useState<string | null>(null);
  const [captureError, setCaptureError] = useState<string | null>(null);
  const [pendingPreset, setPendingPreset] = useState<"classic" | "modern" | null>(null);
  const captureRef = useRef<string | null>(null);
  captureRef.current = capturing;

  const starts = ctx.schema?.starts ?? [];
  const startByKey = (k: string) => starts.find((s) => s.key === k);

  const padKeys = [
    "controls",
    "prompts",
    "ds_triggers",
    "ds_trigger_strength",
    "ds_lightbar",
    "ds_haptics",
    "haptics_gain",
  ];

  const rawProfile = (ctx.currentValue("profile") ?? "").trim().toLowerCase();
  const profile: "classic" | "modern" | "custom" =
    ctx.snap?.controlsEffectiveProfile ??
    (rawProfile === "modern" || rawProfile === "default"
      ? "modern"
      : rawProfile === "custom"
        ? "custom"
        : "classic");
  const isClassic = profile === "classic";
  const effectiveKeyboardDriving =
    ctx.snap?.controlsEffectiveKeyboardDriving ??
    (ctx.currentValue("keyboard_driving") !== undefined
      ? isBoolOn(ctx.currentValue("keyboard_driving"))
      : isClassic);

  const readBinding = (b: BindingAction): { value: string; writeKey: string; def: string } => {
    const def = isClassic ? b.classicDef : b.modernDef;
    const controls = ctx.snap?.controls;
    if (controls) {
      // Match `mouse.rs::build_bindings` lookup order with token validation,
      // while always writing back to the canonical key `b.key`.
      for (const name of b.readOrder) {
        const candidate = controls[name];
        if (isValidBindingEntry(candidate)) {
          return { value: candidate, writeKey: b.key, def };
        }
      }
    }
    return { value: def, writeKey: b.key, def };
  };

  /** Duplicate-key detection scoped per gameplay context with normalized token synonyms and fixed/hidden runtime owners. */
  const duplicateConflicts = useMemo(() => {
    const conflicts = new Map<string, string[]>();
    const contexts: BindContext[] = ["on-foot", "driving", "aircraft"];

    const readRaw = (b: BindingAction): string => {
      const controls = ctx.snap?.controls;
      if (controls) {
        for (const name of b.readOrder) {
          const candidate = controls[name];
          if (isValidBindingEntry(candidate)) return candidate;
        }
      }
      return isClassic ? b.classicDef : b.modernDef;
    };

    const hiddenOwners = (context: BindContext): { key: string; label: string; raw: string }[] => {
      if (context !== "on-foot") return [];
      const controls = ctx.snap?.controls;
      const list: { key: string; label: string; raw: string }[] = [
        { key: "__fixed_1", label: uiT("controls.bind.dpad_up"), raw: "1" },
        { key: "__fixed_2", label: uiT("controls.bind.dpad_down"), raw: "2" },
        { key: "__fixed_3", label: uiT("controls.bind.dpad_left"), raw: "3" },
        { key: "__fixed_4", label: uiT("controls.bind.dpad_right"), raw: "4" },
      ];
      const leftDrag = controls?.["left_stick_drag"];
      const leftDragRaw = isValidBindingEntry(leftDrag) ? leftDrag! : isClassic ? "Mouse4" : "none";
      if (splitTokens(leftDragRaw).length > 0) {
        list.push({ key: "__left_stick_drag", label: uiT("controls.hiddenLeftDrag"), raw: leftDragRaw });
      }
      const rightDrag = controls?.["right_stick_drag"];
      const rightDragRaw = isValidBindingEntry(rightDrag) ? rightDrag! : isClassic ? "R, Mouse5" : "none";
      if (splitTokens(rightDragRaw).length > 0) {
        list.push({ key: "__right_stick_drag", label: uiT("controls.hiddenRightDrag"), raw: rightDragRaw });
      }
      return list;
    };

    for (const context of contexts) {
      const tokenOwners = new Map<string, { key: string; label: string }[]>();
      for (const b of BINDINGS) {
        // Right-stick keys share the on-foot runtime context without colliding with aircraft IJKL.
        if (b.context !== context && !(context === "on-foot" && b.context === "right-stick")) continue;
        const lbl = uiT(b.labelKey);
        for (const tok of splitTokens(readRaw(b))) {
          const list = tokenOwners.get(tok) ?? [];
          list.push({ key: b.key, label: lbl });
          tokenOwners.set(tok, list);
        }
      }
      for (const hidden of hiddenOwners(context)) {
        for (const tok of splitTokens(hidden.raw)) {
          const list = tokenOwners.get(tok) ?? [];
          list.push({ key: hidden.key, label: hidden.label });
          tokenOwners.set(tok, list);
        }
      }

      for (const owners of tokenOwners.values()) {
        if (owners.length < 2) continue;
        for (const owner of owners) {
          if (owner.key.startsWith("__")) continue;
          const others = owners.filter((o) => o.key !== owner.key).map((o) => o.label);
          const prev = conflicts.get(owner.key) ?? [];
          for (const lbl of others) {
            if (!prev.includes(lbl)) prev.push(lbl);
          }
          conflicts.set(owner.key, prev);
        }
      }
    }
    return conflicts;
  }, [ctx.snap, isClassic, uiT]);

  const bindControlKey = (writeKey: string, value: string, actionLabel = uiT("controls.actionBind")) => {
    setCaptureError(null);
    void ctx
      .patch({ controls: { [writeKey]: value, profile: "custom" } })
      .catch((err) => ctx.notify(uiT("controls.actionFailed", { action: actionLabel, error: errText(err) })));
  };

  const bindControlKeyRef = useRef(bindControlKey);
  bindControlKeyRef.current = bindControlKey;
  const uiTRef = useRef(uiT);
  uiTRef.current = uiT;

  useEscapeLayer(
    "controls-capture",
    Boolean(capturing),
    () => {
      setCapturing(null);
      setCaptureError(null);
    },
    ESCAPE_PRIORITY.CAPTURE,
  );
  useEscapeLayer(
    "controls-preset-modal",
    Boolean(pendingPreset),
    () => setPendingPreset(null),
    ESCAPE_PRIORITY.DIALOG,
  );

  useEffect(() => {
    if (!capturing) {
      setCaptureError(null);
      return;
    }
    const targetBinding = BINDINGS.find((b) => b.key === capturing);
    const writeKey = targetBinding ? targetBinding.key : capturing;

    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented) return;
      e.preventDefault();
      e.stopPropagation();
      const key = captureRef.current;
      if (!key) return;
      if (e.key === "Escape") {
        setCapturing(null);
        setCaptureError(null);
        return;
      }
      if (e.key === "Backspace" || e.key === "Delete") {
        setCapturing(null);
        bindControlKeyRef.current(writeKey, "none", uiTRef.current("controls.actionClear"));
        return;
      }
      const name = codeToBinding(e);
      if (!name) {
        setCaptureError(uiTRef.current("controls.unsupportedKey", { key: e.key || e.code }));
        return;
      }
      const reservedKey = RESERVED_ENGINE_HOTKEY_KEYS[name.toUpperCase()];
      if (reservedKey) {
        setCaptureError(
          uiTRef.current("controls.reservedHotkey", {
            key: name.toUpperCase(),
            reason: uiTRef.current(reservedKey),
          })
        );
        return;
      }
      setCapturing(null);
      bindControlKeyRef.current(writeKey, name, uiTRef.current("controls.actionBind"));
    };
    const onMouse = (e: MouseEvent) => {
      if (!captureRef.current) return;
      // Allow clicking explicit quick-action buttons (Bind Esc / Backspace / Delete) without capturing Mouse1.
      if ((e.target as HTMLElement | null)?.closest?.("[data-capture-action]")) {
        return;
      }
      e.preventDefault();
      e.stopPropagation();
      const key = captureRef.current;
      if (!key) return;
      const mapped = e.button >= 0 && e.button < DOM_MOUSE_BUTTONS.length ? DOM_MOUSE_BUTTONS[e.button] : null;
      if (mapped) {
        setCapturing(null);
        bindControlKeyRef.current(writeKey, mapped, uiTRef.current("controls.actionBind"));
      }
    };
    const suppressMouseAux = (e: MouseEvent) => {
      if (!captureRef.current) return;
      if ((e.target as HTMLElement | null)?.closest?.("[data-capture-action]")) {
        return;
      }
      e.preventDefault();
      e.stopPropagation();
    };
    const onBlur = () => {
      setCapturing(null);
      setCaptureError(null);
    };
    const t = window.setTimeout(() => {
      window.addEventListener("keydown", onKey, true);
      window.addEventListener("mousedown", onMouse, true);
      window.addEventListener("mouseup", suppressMouseAux, true);
      window.addEventListener("auxclick", suppressMouseAux, true);
      window.addEventListener("contextmenu", suppressMouseAux, true);
      window.addEventListener("blur", onBlur);
    }, 0);
    return () => {
      window.clearTimeout(t);
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("mousedown", onMouse, true);
      window.removeEventListener("mouseup", suppressMouseAux, true);
      window.removeEventListener("auxclick", suppressMouseAux, true);
      window.removeEventListener("contextmenu", suppressMouseAux, true);
      window.removeEventListener("blur", onBlur);
    };
  }, [capturing]);

  const scalarStarts = ["sensitivity", "invert_y", "wheel_invert", "vehicle_auto_center"].filter((k) => startByKey(k));

  const capturingActionLabel = capturing
    ? (() => {
        const found = BINDINGS.find((b) => b.key === capturing);
        return found ? uiT(found.labelKey) : humanizeKey(capturing, ctx.t, uiT);
      })()
    : "";

  return (
    <div className="flex flex-col gap-4">
      <div>
        <h2 className="text-2xl font-black">{uiT("controls.pageTitle")}</h2>
        <div
          className="l-card-2 px-3 py-2 text-xs leading-snug mt-2 flex items-start gap-2"
          style={{
            color: "var(--text-primary)",
            border: "var(--border-width) solid var(--accent-line)",
          }}
        >
          <AlertTriangle size={14} style={{ color: "var(--accent-2)" }} className="flex-none mt-0.5" />
          <span>
            In-game Xbox pause menu cannot rebind PC keyboard/mouse. Edit bindings here or press F10 -&gt; Controls in-game.
          </span>
        </div>
        <p
          className="l-card-2 px-3 py-2 text-xs leading-snug mt-2"
          style={{ color: "var(--text-muted)" }}
        >
          {uiT("controls.pageGuide")}
        </p>
      </div>

      <Card title={uiT("controls.profileCardTitle")} subtitle={uiT("controls.profileCardSub")}>
        <RowShell
          id="control-profile"
          label={uiT("controls.profileLabel")}
          about={uiT("controls.profileAbout")}
        >
          <SegmentedControl
            options={[
              { value: "classic", label: uiT("controls.profileClassic") },
              { value: "modern", label: uiT("controls.profileModern") },
              { value: "custom", label: uiT("controls.profileCustom") },
            ]}
            value={profile}
            disabled={ctx.disabled}
            ariaLabel={uiT("controls.profileAria")}
            onChange={(v) => {
              const next = v as "classic" | "modern" | "custom";
              if (profile === "custom" && (next === "classic" || next === "modern")) {
                setPendingPreset(next);
                return;
              }
              void ctx.applyControlsProfile(next);
            }}
          />
        </RowShell>
        <p className="text-xs mt-2" style={{ color: "var(--text-muted)" }}>
          {uiT("controls.presetDiffSummary")}
        </p>
        {ctx.resolved?.controlsIni && (
          <div className="text-[11px] mt-1.5 tnum break-all" style={{ color: "var(--text-faint)" }}>
            {uiT("controls.activeFilePath", { path: ctx.resolved.controlsIni })}
          </div>
        )}
        {(ctx.resolved?.controlsShadowed?.length ?? 0) > 0 && (
          <div className="text-xs flex items-start gap-1.5 mt-1.5" style={{ color: "var(--warn)" }}>
            <AlertTriangle size={13} className="flex-none mt-0.5" />
            <span>
              {uiT("controls.shadowedFilesWarn", {
                paths: ctx.resolved!.controlsShadowed!.join(", "),
              })}
            </span>
          </div>
        )}
      </Card>

      <Card title={uiT("controls.mouseDrivingTitle")} subtitle={uiT("controls.mouseDrivingSub")}>
        {scalarStarts.map((k) => {
          const s = startByKey(k);
          return s ? <StartControl key={k} start={s} /> : null;
        })}
        <ToggleControlRow
          controlKey="keyboard_driving"
          effectiveValue={effectiveKeyboardDriving}
          label={uiT("controls.keyboardDrivingLabel")}
          about={uiT("controls.keyboardDrivingAbout")}
        />
        <ToggleControlRow
          controlKey="lmb_melee"
          label={uiT("controls.lmbMeleeLabel")}
          about={uiT("controls.lmbMeleeAbout")}
        />
        <ToggleControlRow
          controlKey="flight_mouse"
          label={uiT("controls.flightMouseLabel")}
          about={uiT("controls.flightMouseAbout")}
        />
        {NUMERIC_SCALARS.map((s) => (
          <ScalarRow
            key={s.key}
            scalarKey={s.key}
            label={uiT(s.labelKey)}
            hint={uiT(s.hintKey)}
            min={s.min}
            max={s.max}
            def={s.def}
          />
        ))}
      </Card>

      <Card title={uiT("controls.padCardTitle")} subtitle={uiT("controls.padCardSub")}>
        {padKeys.map((k) => {
          const s = startByKey(k);
          return s ? <StartControl key={k} start={s} /> : null;
        })}
      </Card>

      <Card
        title={uiT("controls.keybindingsTitle")}
        subtitle={uiT("controls.keybindingsSub")}
        right={
          capturing ? (
            <span className="l-badge" style={{ color: "var(--warn)", borderColor: "var(--warn)" }}>
              {uiT("controls.listening", { action: capturingActionLabel })}
            </span>
          ) : undefined
        }
      >
        <div
          className="text-[12px] px-3 py-2 rounded-md mb-3 flex items-center gap-2"
          style={{
            background: "var(--bg-card-2)",
            border: "var(--border-width) solid var(--border-subtle)",
            color: "var(--text-muted)",
          }}
        >
          <AlertTriangle size={13} style={{ color: "var(--warn)" }} className="flex-none" />
          <span>Changing keybinds requires restarting the game to refresh in-game HUD/F10 prompts.</span>
        </div>
        {captureError && (
          <div
            className="text-xs flex items-center gap-1.5 mb-3 px-2.5 py-1.5 rounded border"
            style={{ color: "var(--warn)", borderColor: "var(--warn)" }}
          >
            <AlertTriangle size={13} className="flex-none" />
            <span>{captureError}</span>
          </div>
        )}
        {(["on-foot", "right-stick", "driving", "aircraft"] as BindContext[]).map((context) => {
          const items = BINDINGS.filter((b) => b.context === context);
          const meta = CONTEXT_META[context];
          const contextTitle = uiT(meta.titleKey);
          return (
            <div key={context} className="mb-5 last:mb-0">
              <div className="flex items-baseline justify-between gap-2 pb-1.5 mb-1 border-b" style={{ borderColor: "var(--border-strong)" }}>
                <h4 className="text-xs font-bold uppercase tracking-wider" style={{ color: "var(--accent-2)" }}>
                  {contextTitle}
                </h4>
                <span className="text-[11px]" style={{ color: "var(--text-faint)" }}>
                  {uiT(meta.subtitleKey)}
                </span>
              </div>
              <div className="grid grid-cols-1 lg:grid-cols-2 gap-x-6">
                {items.map((b) => {
                  const { value, writeKey, def } = readBinding(b);
                  const conflictLabels = duplicateConflicts.get(b.key);
                  const isCapturing = capturing === b.key;
                  const iniTooltip = `controls.ini key: ${b.key}${
                    b.aliases?.length ? ` (alias: ${b.aliases.join(", ")})` : ""
                  } → ${b.padButton}`;
                  return (
                    <div
                      key={b.key}
                      id={`control-${b.key}`}
                      className={`flex items-center justify-between gap-3 py-2 border-b ${ctx.highlightKey === b.key ? "l-flash rounded px-1" : ""}`}
                      style={{ borderColor: "var(--border)" }}
                    >
                      <div className="min-w-0">
                        <div className="font-semibold text-[13px] truncate cursor-help" title={iniTooltip}>
                          {toTitleCaseBinding(b.key, uiT(b.labelKey))}
                        </div>
                        <div className="text-[11px] mono-sm flex items-center gap-1.5 flex-wrap" style={{ color: "var(--text-faint)" }} title={iniTooltip}>
                          <span>{b.padButton}</span>
                          <span>·</span>
                          <span>INI key: {b.key}</span>
                          <span>·</span>
                          <span>{uiT("controls.defaultVal", { pad: "", def }).replace(/^\s*·\s*/, "")}</span>
                        </div>
                        {conflictLabels && conflictLabels.length > 0 && (
                          <div className="text-xs flex items-center gap-1 mt-0.5" style={{ color: "var(--warn)" }}>
                            <AlertTriangle size={12} className="flex-none" />
                            <span>{uiT("controls.duplicateWarn", { context: contextTitle, other: conflictLabels.join(", ") })}</span>
                          </div>
                        )}
                      </div>
                      <div className="flex gap-1.5 flex-none items-center flex-wrap justify-end">
                        {isCapturing && (
                          <>
                            <button
                              type="button"
                              data-capture-action="1"
                              className="l-btn !px-2 !min-h-[28px] text-xs"
                              disabled={ctx.hardLocked}
                              title={uiT("controls.bindEscTip")}
                              onClick={() => {
                                setCapturing(null);
                                bindControlKey(writeKey, "ESC", uiT("controls.actionBind"));
                              }}
                            >
                              {uiT("controls.bindEsc")}
                            </button>
                            <button
                              type="button"
                              data-capture-action="1"
                              className="l-btn !px-2 !min-h-[28px] text-xs"
                              disabled={ctx.hardLocked}
                              title={uiT("controls.bindBackspaceTip")}
                              onClick={() => {
                                setCapturing(null);
                                bindControlKey(writeKey, "BACKSPACE", uiT("controls.actionBind"));
                              }}
                            >
                              {uiT("controls.bindBackspace")}
                            </button>
                            <button
                              type="button"
                              data-capture-action="1"
                              className="l-btn !px-2 !min-h-[28px] text-xs"
                              disabled={ctx.hardLocked}
                              title={uiT("controls.bindDeleteTip")}
                              onClick={() => {
                                setCapturing(null);
                                bindControlKey(writeKey, "DELETE", uiT("controls.actionBind"));
                              }}
                            >
                              {uiT("controls.bindDelete")}
                            </button>
                          </>
                        )}
                        <button
                          type="button"
                          data-capture-action={isCapturing ? "1" : undefined}
                          className={`l-btn !min-w-[112px] tnum ${isCapturing ? "l-btn-primary" : ""}`}
                          disabled={ctx.hardLocked}
                          onClick={() => setCapturing(isCapturing ? null : b.key)}
                          title={uiT("controls.clickToBindTip")}
                        >
                          {isCapturing ? (
                            <>
                              <MousePointerClick size={13} /> {uiT("controls.pressKey")}
                            </>
                          ) : (
                            value
                          )}
                        </button>
                        <button
                          type="button"
                          data-capture-action={isCapturing ? "1" : undefined}
                          className="l-btn !min-h-[28px]"
                          disabled={ctx.hardLocked}
                          title={uiT("controls.clearToNoneTip")}
                          onClick={() => {
                            if (isCapturing) setCapturing(null);
                            bindControlKey(writeKey, "none", uiT("controls.actionClear"));
                          }}
                        >
                          {uiT("common.clear")}
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>
            </div>
          );
        })}
        <p className="text-xs mt-3" style={{ color: "var(--text-muted)" }}>
          {uiT("controls.duplicateFootnote")}
        </p>
        <p className="text-xs mt-1.5" style={{ color: "var(--text-faint)" }}>
          {uiT("controls.conditionalHotkeysNote")}
        </p>
      </Card>

      {pendingPreset && (
        <Modal title={uiT("controls.presetConfirmTitle")} onClose={() => setPendingPreset(null)}>
          <p className="text-sm leading-relaxed">
            {uiT("controls.presetConfirmBody", {
              preset:
                pendingPreset === "classic"
                  ? uiT("controls.profileClassic")
                  : uiT("controls.profileModern"),
            })}
          </p>
          <div className="flex gap-2 justify-end mt-5">
            <button type="button" className="l-btn" onClick={() => setPendingPreset(null)}>
              {uiT("common.cancel")}
            </button>
            <button
              type="button"
              className="l-btn l-btn-primary"
              disabled={ctx.disabled}
              onClick={() => {
                const target = pendingPreset;
                setPendingPreset(null);
                void ctx.applyControlsProfile(target);
              }}
            >
              {uiT("controls.presetConfirmBtn")}
            </button>
          </div>
        </Modal>
      )}
    </div>
  );
}

function ToggleControlRow({
  controlKey,
  effectiveValue,
  label,
  about,
}: {
  controlKey: string;
  effectiveValue?: boolean;
  label: string;
  about: string;
}) {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const raw = ctx.currentValue(controlKey);
  const defaultOn = effectiveValue ?? false;
  const on = raw !== undefined ? isBoolOn(raw) : defaultOn;
  return (
    <RowShell
      id={`control-${controlKey}`}
      label={label}
      about={about}
      modified={raw !== undefined && isBoolOn(raw) !== defaultOn}
      highlight={ctx.highlightKey === controlKey}
    >
      <SegmentedControl
        options={[
          { value: "0", label: uiT("common.off") },
          { value: "1", label: uiT("common.on") },
        ]}
        value={on ? "1" : "0"}
        disabled={ctx.hardLocked}
        ariaLabel={label}
        onChange={(v) =>
          void ctx.setControlValue(controlKey, v).catch((err) => {
            ctx.notify(uiT("controls.actionFailed", { action: label, error: errText(err) }));
          })
        }
      />
    </RowShell>
  );
}

function ScalarRow({
  scalarKey,
  label,
  hint,
  min,
  max,
  def,
}: {
  scalarKey: string;
  label: string;
  hint: string;
  min: number;
  max: number;
  def: number;
}) {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [draft, setDraft] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const storedRaw = ctx.currentValue(scalarKey);
  const value = draft ?? storedRaw ?? "";

  const parsedStored = storedRaw !== undefined ? Number(storedRaw.trim()) : NaN;
  const clampedNote =
    storedRaw !== undefined && Number.isFinite(parsedStored) && (parsedStored < min || parsedStored > max)
      ? uiT("controls.scalarClampedHint", {
          val: String(Math.min(max, Math.max(min, parsedStored))),
        })
      : null;

  const commit = () => {
    if (draft === null) return;
    const trimmed = draft.trim();
    if (trimmed === (storedRaw ?? "")) {
      setDraft(null);
      setError(null);
      return;
    }
    if (trimmed === "") {
      setError(null);
      void ctx
        .setControlValue(scalarKey, "")
        .then(() => setDraft(null))
        .catch((err) => {
          ctx.notify(uiT("controls.actionFailed", { action: label, error: errText(err) }));
        });
      return;
    }
    const num = Number(trimmed);
    if (!Number.isFinite(num)) {
      setError(uiT("controls.scalarInvalid", { min: String(min), max: String(max) }));
      return;
    }
    const clamped = Math.min(max, Math.max(min, num));
    const normalized = String(clamped);
    setError(null);
    void ctx
      .setControlValue(scalarKey, normalized)
      .then(() => setDraft(null))
      .catch((err) => {
        ctx.notify(uiT("controls.actionFailed", { action: label, error: errText(err) }));
      });
  };

  return (
    <RowShell
      id={`control-${scalarKey}`}
      label={label}
      about={clampedNote ? `${hint} (${clampedNote})` : hint}
      modified={storedRaw !== undefined && (!Number.isFinite(parsedStored) || parsedStored !== def)}
      highlight={ctx.highlightKey === scalarKey}
    >
      <div className="flex flex-col items-end gap-1">
        <input
          className="l-input min-w-[130px] tnum"
          value={value}
          placeholder={`${def}`}
          disabled={ctx.hardLocked}
          aria-label={label}
          onChange={(e) => {
            setDraft(e.target.value);
            if (error) setError(null);
          }}
          onBlur={commit}
          onKeyDown={(e) => {
            if (e.key === "Enter") (e.target as HTMLInputElement).blur();
          }}
        />
        {error && (
          <span className="text-[11px]" style={{ color: "var(--warn)" }}>
            {error}
          </span>
        )}
      </div>
    </RowShell>
  );
}

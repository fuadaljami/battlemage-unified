import { useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, MousePointerClick } from "lucide-react";
import { useLauncher } from "../context";
import { errText, humanizeKey } from "../lib/format";
import type { UiKey } from "../lib/i18n";
import { Card, Modal, RowShell, SegmentedControl, StartControl } from "../components/ui";

type BindContext = "on-foot" | "driving" | "aircraft";

interface BindingAction {
  /** Canonical controls.ini key read/written by `crates/larp-hle/src/modules/gameinput/mouse.rs`. */
  key: string;
  /** Optional Darner/pad aliases accepted by `mouse.rs::build_bindings` (checked before `key`). */
  aliases?: string[];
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
  { key: "move_up", aliases: ["moveup"], labelKey: "controls.bind.move_up", padButton: "LS Up", context: "on-foot", modernDef: "W", classicDef: "W" },
  { key: "move_down", aliases: ["movedown"], labelKey: "controls.bind.move_down", padButton: "LS Down", context: "on-foot", modernDef: "S", classicDef: "S" },
  { key: "move_left", aliases: ["moveleft"], labelKey: "controls.bind.move_left", padButton: "LS Left", context: "on-foot", modernDef: "A", classicDef: "A" },
  { key: "move_right", aliases: ["moveright"], labelKey: "controls.bind.move_right", padButton: "LS Right", context: "on-foot", modernDef: "D", classicDef: "D" },
  { key: "sprint", aliases: ["a"], labelKey: "controls.bind.sprint", padButton: "Xbox A", context: "on-foot", modernDef: "Shift", classicDef: "Space" },
  { key: "jump", aliases: ["x"], labelKey: "controls.bind.jump", padButton: "Xbox X", context: "on-foot", modernDef: "Space", classicDef: "B" },
  { key: "reload", aliases: ["b"], labelKey: "controls.bind.reload", padButton: "Xbox B", context: "on-foot", modernDef: "R", classicDef: "Ctrl" },
  { key: "enter_vehicle", aliases: ["y"], labelKey: "controls.bind.enter_vehicle", padButton: "Xbox Y", context: "on-foot", modernDef: "F", classicDef: "F, E" },
  { key: "interact", labelKey: "controls.bind.interact", padButton: "D-pad Right", context: "on-foot", modernDef: "E", classicDef: "none" },
  { key: "weapon_wheel", aliases: ["lb"], labelKey: "controls.bind.weapon_wheel", padButton: "Xbox LB", context: "on-foot", modernDef: "Tab", classicDef: "Tab" },
  { key: "cover", aliases: ["rb"], labelKey: "controls.bind.cover", padButton: "Xbox RB", context: "on-foot", modernDef: "Q", classicDef: "Q, Mouse3" },
  { key: "crouch", aliases: ["ls"], labelKey: "controls.bind.crouch", padButton: "Xbox LS", context: "on-foot", modernDef: "Ctrl", classicDef: "Shift" },
  { key: "look_behind", aliases: ["rs"], labelKey: "controls.bind.look_behind", padButton: "Xbox RS", context: "on-foot", modernDef: "C", classicDef: "C" },
  { key: "focus", labelKey: "controls.bind.focus", padButton: "LS + RS", context: "on-foot", modernDef: "CapsLock", classicDef: "CapsLock" },
  { key: "menu", aliases: ["start"], labelKey: "controls.bind.menu", padButton: "Start", context: "on-foot", modernDef: "Esc", classicDef: "Esc" },
  { key: "view", aliases: ["back", "select"], labelKey: "controls.bind.view", padButton: "Back", context: "on-foot", modernDef: "V", classicDef: "V, M" },
  { key: "dpad_up", aliases: ["dpadup"], labelKey: "controls.bind.dpad_up", padButton: "D-pad Up", context: "on-foot", modernDef: "Up", classicDef: "Up, T" },
  { key: "dpad_down", aliases: ["dpaddown"], labelKey: "controls.bind.dpad_down", padButton: "D-pad Down", context: "on-foot", modernDef: "Down", classicDef: "Down" },
  { key: "dpad_left", aliases: ["dpadleft"], labelKey: "controls.bind.dpad_left", padButton: "D-pad Left", context: "on-foot", modernDef: "Left", classicDef: "Left" },
  { key: "dpad_right", aliases: ["dpadright"], labelKey: "controls.bind.dpad_right", padButton: "D-pad Right", context: "on-foot", modernDef: "Right", classicDef: "Right" },
  { key: "shoot_key", aliases: ["rt"], labelKey: "controls.bind.shoot_key", padButton: "Xbox RT", context: "on-foot", modernDef: "X", classicDef: "X" },
  { key: "aim_key", aliases: ["lt"], labelKey: "controls.bind.aim_key", padButton: "Xbox LT", context: "on-foot", modernDef: "Z", classicDef: "Z" },
  { key: "walk", labelKey: "controls.bind.walk", padButton: "Slow walk", context: "on-foot", modernDef: "none", classicDef: "G" },
  { key: "handbrake", labelKey: "controls.bind.handbrake", padButton: "Vehicle A", context: "driving", modernDef: "Space", classicDef: "Space" },
  { key: "horn", labelKey: "controls.bind.horn", padButton: "Vehicle LS", context: "driving", modernDef: "none", classicDef: "G" },
  { key: "radio_wheel", labelKey: "controls.bind.radio_wheel", padButton: "Vehicle D-pad Left", context: "driving", modernDef: "none", classicDef: "Q" },
  { key: "headlights", labelKey: "controls.bind.headlights", padButton: "Vehicle X", context: "driving", modernDef: "none", classicDef: "H" },
  { key: "flight_fire", aliases: ["flightfire"], labelKey: "controls.bind.flight_fire", padButton: "Pilot RB", context: "aircraft", modernDef: "none", classicDef: "Space, Num0" },
  { key: "flight_gear", aliases: ["flightgear"], labelKey: "controls.bind.flight_gear", padButton: "Pilot LS", context: "aircraft", modernDef: "none", classicDef: "G" },
];

const RESERVED_ENGINE_HOTKEY_KEYS: Record<string, UiKey> = {
  F7: "controls.reservedF7",
  F9: "controls.reservedF9",
  F10: "controls.reservedF10",
};

const NUMERIC_SCALARS: { key: string; labelKey: UiKey; hintKey: UiKey }[] = [
  { key: "ads_sensitivity", labelKey: "controls.adsSensLabel", hintKey: "controls.adsSensHint" },
  { key: "walk_scale", labelKey: "controls.walkScaleLabel", hintKey: "controls.walkScaleHint" },
  { key: "stick_drag_range", labelKey: "controls.stickDragLabel", hintKey: "controls.stickDragHint" },
];

function codeToBinding(e: KeyboardEvent): string | null {
  const code = e.code;
  if (code.startsWith("Key")) return code.slice(3);
  if (code.startsWith("Digit")) return code.slice(5);
  if (code.startsWith("Numpad")) {
    const rest = code.slice(6);
    if (/^\d$/.test(rest)) return `Num${rest}`;
    if (rest === "Add") return "NumAdd";
    if (rest === "Subtract") return "NumSubtract";
    if (rest === "Multiply") return "NumMultiply";
    if (rest === "Divide") return "NumDivide";
    if (rest === "Decimal") return "Num.";
    if (rest === "Enter") return "Enter";
    return rest;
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
  if (code.startsWith("F") && /^F\d{1,2}$/.test(code)) return code;
  return e.key && e.key.length === 1 ? e.key.toUpperCase() : null;
}

function splitTokens(raw: string): string[] {
  return raw
    .split(",")
    .map((s) => s.trim().toLowerCase())
    .filter((s) => s.length > 0 && s !== "none" && s !== "unbound");
}

function isBoolOn(val: string | undefined): boolean {
  const s = (val ?? "0").trim().toLowerCase();
  return s === "1" || s === "true" || s === "on" || s === "yes";
}

export default function ControlsPage() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [capturing, setCapturing] = useState<string | null>(null);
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

  const profile = (ctx.currentValue("profile") ?? "classic").trim().toLowerCase();
  const isClassic = profile === "classic";

  const readBinding = (b: BindingAction): { value: string; writeKey: string; def: string } => {
    const def = isClassic ? b.classicDef : b.modernDef;
    const controls = ctx.snap?.controls;
    if (controls) {
      // Match `mouse.rs::build_bindings` lookup order: aliases first, then canonical key.
      for (const alias of b.aliases ?? []) {
        if (controls[alias] !== undefined) {
          return { value: controls[alias], writeKey: alias, def };
        }
      }
      if (controls[b.key] !== undefined) {
        return { value: controls[b.key], writeKey: b.key, def };
      }
    }
    return { value: def, writeKey: b.key, def };
  };

  /** Duplicate-key detection strictly scoped per gameplay context (`on-foot`, `driving`, `aircraft`). */
  const duplicateConflicts = useMemo(() => {
    const conflicts = new Map<string, string[]>();
    const contexts: BindContext[] = ["on-foot", "driving", "aircraft"];

    for (const context of contexts) {
      const tokenOwners = new Map<string, BindingAction[]>();
      for (const b of BINDINGS) {
        if (b.context !== context) continue;
        const raw = (() => {
          const controls = ctx.snap?.controls;
          if (controls) {
            for (const alias of b.aliases ?? []) {
              if (controls[alias] !== undefined) return controls[alias];
            }
            if (controls[b.key] !== undefined) return controls[b.key];
          }
          return isClassic ? b.classicDef : b.modernDef;
        })();

        for (const tok of splitTokens(raw)) {
          const list = tokenOwners.get(tok) ?? [];
          list.push(b);
          tokenOwners.set(tok, list);
        }
      }

      for (const owners of tokenOwners.values()) {
        if (owners.length < 2) continue;
        for (const owner of owners) {
          const others = owners.filter((o) => o.key !== owner.key).map((o) => uiT(o.labelKey));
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
    void ctx
      .patch({ controls: { [writeKey]: value, profile: "custom" } })
      .catch((err) => ctx.notify(uiT("controls.actionFailed", { action: actionLabel, error: errText(err) })));
  };

  useEffect(() => {
    if (!capturing) return;
    const targetBinding = BINDINGS.find((b) => b.key === capturing);
    const writeKey = targetBinding ? readBinding(targetBinding).writeKey : capturing;

    const onKey = (e: KeyboardEvent) => {
      e.preventDefault();
      e.stopPropagation();
      const key = captureRef.current;
      setCapturing(null);
      if (!key) return;
      if (e.key === "Escape") return;
      if (e.key === "Backspace" || e.key === "Delete") {
        bindControlKey(writeKey, "none", uiT("controls.actionClear"));
        return;
      }
      const name = codeToBinding(e);
      if (name) {
        const reservedKey = RESERVED_ENGINE_HOTKEY_KEYS[name.toUpperCase()];
        if (reservedKey) {
          ctx.notify(
            uiT("controls.reservedHotkey", { key: name.toUpperCase(), reason: uiT(reservedKey) })
          );
          return;
        }
        bindControlKey(writeKey, name, uiT("controls.actionBind"));
      }
    };
    const onMouse = (e: MouseEvent) => {
      if (!captureRef.current) return;
      // Allow clicking explicit quick-action buttons (Bind Esc / Bind Backspace) without capturing Mouse1.
      if ((e.target as HTMLElement | null)?.closest?.("[data-capture-action]")) {
        return;
      }
      e.preventDefault();
      e.stopPropagation();
      const key = captureRef.current;
      setCapturing(null);
      if (!key) return;
      if (e.button >= 0 && e.button <= 4) {
        bindControlKey(writeKey, `Mouse${e.button + 1}`, uiT("controls.actionBind"));
      }
    };
    const t = window.setTimeout(() => {
      window.addEventListener("keydown", onKey, true);
      window.addEventListener("mousedown", onMouse, true);
    }, 0);
    return () => {
      window.clearTimeout(t);
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("mousedown", onMouse, true);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [capturing, ctx]);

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
            value={profile === "modern" || profile === "custom" ? profile : "classic"}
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
      </Card>

      <Card title={uiT("controls.mouseDrivingTitle")} subtitle={uiT("controls.mouseDrivingSub")}>
        {scalarStarts.map((k) => {
          const s = startByKey(k);
          return s ? <StartControl key={k} start={s} /> : null;
        })}
        <ToggleControlRow
          controlKey="keyboard_driving"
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
          <ScalarRow key={s.key} scalarKey={s.key} label={uiT(s.labelKey)} hint={uiT(s.hintKey)} />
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
        {(["on-foot", "driving", "aircraft"] as BindContext[]).map((context) => {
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
                          {uiT(b.labelKey)}
                        </div>
                        <div className="text-xs tnum" style={{ color: "var(--text-faint)" }} title={iniTooltip}>
                          {uiT("controls.defaultVal", { pad: b.padButton, def })}
                        </div>
                        {conflictLabels && conflictLabels.length > 0 && (
                          <div className="text-xs flex items-center gap-1 mt-0.5" style={{ color: "var(--warn)" }}>
                            <AlertTriangle size={12} className="flex-none" />
                            <span>{uiT("controls.duplicateWarn", { context: contextTitle, other: conflictLabels[0] })}</span>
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
                              disabled={ctx.disabled}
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
                              disabled={ctx.disabled}
                              title={uiT("controls.bindBackspaceTip")}
                              onClick={() => {
                                setCapturing(null);
                                bindControlKey(writeKey, "BACKSPACE", uiT("controls.actionBind"));
                              }}
                            >
                              {uiT("controls.bindBackspace")}
                            </button>
                          </>
                        )}
                        <button
                          type="button"
                          data-capture-action={isCapturing ? "1" : undefined}
                          className={`l-btn !min-w-[112px] tnum ${isCapturing ? "l-btn-primary" : ""}`}
                          disabled={ctx.disabled}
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
                          disabled={ctx.disabled}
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
  label,
  about,
}: {
  controlKey: string;
  label: string;
  about: string;
}) {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const on = isBoolOn(ctx.currentValue(controlKey));
  return (
    <RowShell
      id={`control-${controlKey}`}
      label={label}
      about={about}
      modified={on}
      highlight={ctx.highlightKey === controlKey}
    >
      <SegmentedControl
        options={[
          { value: "0", label: uiT("common.off") },
          { value: "1", label: uiT("common.on") },
        ]}
        value={on ? "1" : "0"}
        disabled={ctx.disabled}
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
}: {
  scalarKey: string;
  label: string;
  hint: string;
}) {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [draft, setDraft] = useState<string | null>(null);
  const value = draft ?? ctx.currentValue(scalarKey) ?? "";
  return (
    <RowShell
      id={`control-${scalarKey}`}
      label={label}
      about={hint}
      modified={ctx.currentValue(scalarKey) !== undefined}
      highlight={ctx.highlightKey === scalarKey}
    >
      <input
        className="l-input min-w-[130px] tnum"
        value={value}
        placeholder={uiT("common.defaultParen")}
        disabled={ctx.disabled}
        aria-label={label}
        onChange={(e) => setDraft(e.target.value)}
        onBlur={() => {
          if (draft !== null && draft !== (ctx.currentValue(scalarKey) ?? "")) {
            void ctx
              .setControlValue(scalarKey, draft)
              .then(() => setDraft(null))
              .catch((err) => {
                ctx.notify(uiT("controls.actionFailed", { action: label, error: errText(err) }));
              });
          }
        }}
        onKeyDown={(e) => {
          if (e.key === "Enter") (e.target as HTMLInputElement).blur();
        }}
      />
    </RowShell>
  );
}

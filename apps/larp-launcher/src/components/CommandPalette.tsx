import { openIncident } from "../components/IncidentDialog";
import { useEffect, useMemo, useRef, useState } from "react";
import {
  Activity,
  CornerDownLeft,
  Flame,
  FolderOpen,
  Gamepad2,
  HeartPulse,
  History,
  MonitorDown,
  Play,
  Puzzle,
  Search,
  Settings2,
  Sparkles,
} from "lucide-react";
import { useLauncher, type PageId } from "../context";
import { ipc } from "../ipc-contract";
import { errText, humanizeKey } from "../lib/format";
import { ESCAPE_PRIORITY } from "../lib/escapeLayer";
import { useEscapeLayer } from "../lib/useEscapeLayer";

interface PaletteItem {
  id: string;
  group: "Pages" | "Actions" | "Settings" | "Controls";
  label: string;
  meta: string;
  icon: typeof Play;
  run: () => void;
}

const DEAD_START_KEYS = new Set(["panel_shown", "graphics_preset"]);

export function CommandPalette() {
  const ctx = useLauncher();
  const [query, setQuery] = useState("");
  const [activeIdx, setActiveIdx] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);

  useEscapeLayer(
    "command-palette",
    ctx.commandPaletteOpen,
    () => ctx.setCommandPaletteOpen(false),
    ESCAPE_PRIORITY.PALETTE,
  );

  useEffect(() => {
    if (ctx.commandPaletteOpen) {
      setQuery("");
      setActiveIdx(0);
      window.requestAnimationFrame(() => inputRef.current?.focus());
    }
  }, [ctx.commandPaletteOpen]);

  const items = useMemo<PaletteItem[]>(() => {
    const close = () => ctx.setCommandPaletteOpen(false);
    const goPage = (p: PageId) => {
      ctx.setPage(p);
      close();
    };

    const pages: PaletteItem[] = [
      { id: "p-play", group: "Pages", label: "Play", meta: "Ctrl+1", icon: Play, run: () => goPage("play") },
      { id: "p-gfx", group: "Pages", label: "Graphics", meta: "Ctrl+2", icon: Settings2, run: () => goPage("graphics") },
      { id: "p-ctrl", group: "Pages", label: "Controls", meta: "Ctrl+3", icon: Gamepad2, run: () => goPage("controls") },
      { id: "p-saves", group: "Pages", label: "Saves & Backups", meta: "Ctrl+4", icon: History, run: () => goPage("saves") },
      { id: "p-doc", group: "Pages", label: "System Check", meta: "Ctrl+5", icon: HeartPulse, run: () => goPage("doctor") },
      { id: "p-sdk", group: "Pages", label: "Graphics Tools", meta: "Ctrl+6", icon: Puzzle, run: () => goPage("sdk") },
      { id: "p-bench", group: "Pages", label: "Benchmark", meta: "Ctrl+7", icon: Activity, run: () => goPage("benchmark") },
    ];

    const actions: PaletteItem[] = [
      {
        id: "a-warm",
        group: "Actions",
        label: "Pre-compile Shaders (Warm)",
        meta: "Run offline shader warm",
        icon: Flame,
        run: () => {
          close();
          void ctx.startWarm();
        },
      },
      {
        id: "a-wizard",
        group: "Actions",
        label: "Re-open Setup Wizard",
        meta: "4-step onboarding",
        icon: Sparkles,
        run: () => {
          close();
          ctx.setWizardOpen(true);
        },
      },
      {
        id: "a-game-dir",
        group: "Actions",
        label: "Open Game Folder",
        meta: "Explorer",
        icon: FolderOpen,
        run: () => {
          close();
          void ipc.openFolder("game").catch((e) => ctx.notify(errText(e)));
        },
      },
      {
        id: "a-logs-dir",
        group: "Actions",
        label: "Open Logs Folder",
        meta: "Explorer",
        icon: FolderOpen,
        run: () => {
          close();
          void ipc.openFolder("logs").catch((e) => ctx.notify(errText(e)));
        },
      },
      {
        id: "a-zip-logs",
        group: "Actions",
        label: "Fix or report a problem",
        meta: "Bug report",
        icon: MonitorDown,
        run: () => {
          close();
          openIncident(Boolean(ctx.crashDiagnosis));
        },
      },
    ];

    const settings: PaletteItem[] = (ctx.schema?.settings ?? [])
      .filter((s) => !s.noReader)
      .map((s) => ({
        id: `s-${s.key}`,
        group: "Settings",
        label: s.label || humanizeKey(s.key),
        meta: s.key,
        icon: Settings2,
        run: () => {
          close();
          ctx.jumpTo(s.key, "graphics", "setting");
        },
      }));

    const starts: PaletteItem[] = (ctx.schema?.starts ?? [])
      .filter((s) => !DEAD_START_KEYS.has(s.key))
      .map((s) => ({
        id: `st-${s.key}`,
        group: "Settings",
        label: humanizeKey(s.key),
        meta: s.key,
        icon: Settings2,
        run: () => {
          close();
          ctx.jumpTo(s.key, s.store === "controls" ? "controls" : "graphics", "start");
        },
      }));

    return [...pages, ...actions, ...settings, ...starts];
  }, [ctx]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return items.slice(0, 14);
    return items
      .filter(
        (it) =>
          it.label.toLowerCase().includes(q) ||
          it.meta.toLowerCase().includes(q) ||
          it.group.toLowerCase().includes(q),
      )
      .slice(0, 18);
  }, [items, query]);

  useEffect(() => {
    setActiveIdx(0);
  }, [query]);

  if (!ctx.commandPaletteOpen) return null;

  return (
    <div
      className="fixed inset-0 z-50 flex items-start justify-center pt-[12vh] px-4"
      style={{ background: "rgba(6, 8, 14, 0.72)" }}
      role="dialog"
      aria-modal="true"
      aria-label="Command palette"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) ctx.setCommandPaletteOpen(false);
      }}
    >
      <div
        className="w-full max-w-[580px] rounded-xl overflow-hidden flex flex-col"
        style={{
          background: "var(--bg-panel)",
          border: "var(--border-width) solid var(--border-default)",
          boxShadow: "var(--shadow)",
        }}
      >
        <div
          className="flex items-center gap-2.5 px-4 h-12"
          style={{ borderBottom: "var(--border-width) solid var(--border-subtle)" }}
        >
          <Search size={16} style={{ color: "var(--text-muted)" }} />
          <input
            ref={inputRef}
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="Jump to page, action, or setting…"
            aria-label="Search commands and settings"
            className="flex-1 bg-transparent border-0 outline-none text-[13.5px]"
            style={{ color: "var(--text-primary)" }}
            onKeyDown={(e) => {
              if (e.defaultPrevented || e.key === "Escape") {
                return;
              } else if (e.key === "ArrowDown") {
                e.preventDefault();
                setActiveIdx((i) => Math.min(filtered.length - 1, i + 1));
              } else if (e.key === "ArrowUp") {
                e.preventDefault();
                setActiveIdx((i) => Math.max(0, i - 1));
              } else if (e.key === "Enter" && filtered[activeIdx]) {
                e.preventDefault();
                filtered[activeIdx].run();
              }
            }}
          />
          <kbd
            className="mono-sm px-1.5 py-0.5 rounded text-[10px]"
            style={{
              background: "var(--bg-high)",
              border: "var(--border-width) solid var(--border-subtle)",
              color: "var(--text-muted)",
            }}
          >
            Esc
          </kbd>
        </div>

        <ul className="max-h-[340px] overflow-y-auto p-1.5" role="listbox">
          {filtered.length === 0 ? (
            <li className="px-3 py-6 text-center text-xs" style={{ color: "var(--text-muted)" }}>
              No matching pages, actions, or settings.
            </li>
          ) : (
            filtered.map((item, idx) => {
              const Icon = item.icon;
              const selected = idx === activeIdx;
              return (
                <li key={item.id} role="option" aria-selected={selected}>
                  <button
                    type="button"
                    onMouseEnter={() => setActiveIdx(idx)}
                    onClick={() => item.run()}
                    className="w-full flex items-center gap-3 px-3 py-2 rounded-md text-left cursor-pointer"
                    style={{
                      background: selected ? "var(--bg-high)" : "transparent",
                      color: selected ? "var(--text-primary)" : "var(--text-muted)",
                    }}
                  >
                    <Icon
                      size={15}
                      style={{ color: selected ? "var(--accent-2)" : "var(--text-faint)" }}
                    />
                    <span className="flex-1 min-w-0 truncate font-medium text-[13px]">
                      {item.label}
                    </span>
                    <span className="mono-sm text-[11px]" style={{ color: "var(--text-faint)" }}>
                      {item.meta}
                    </span>
                    {selected && (
                      <CornerDownLeft size={13} style={{ color: "var(--accent-2)" }} />
                    )}
                  </button>
                </li>
              );
            })
          )}
        </ul>
      </div>
    </div>
  );
}

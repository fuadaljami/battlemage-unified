import { useEffect, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Minus, Search, Square, Copy, X } from "lucide-react";
import brandIcon from "../assets/brand-icon.png";

function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export function Titlebar({
  version,
  onOpenPalette,
}: {
  version: string;
  onOpenPalette: () => void;
}) {
  const [maximized, setMaximized] = useState(false);

  useEffect(() => {
    if (!isTauriRuntime()) return;
    const win = getCurrentWindow();
    void win.isMaximized().then(setMaximized).catch(() => {});
    const unlisten = win.onResized(() => {
      void win.isMaximized().then(setMaximized).catch(() => {});
    });
    return () => {
      void unlisten.then((fn) => fn()).catch(() => {});
    };
  }, []);

  const handleToggleMaximize = () => {
    if (!isTauriRuntime()) return;
    void getCurrentWindow().toggleMaximize().catch(() => {});
  };

  const handleMinimize = () => {
    if (!isTauriRuntime()) return;
    void getCurrentWindow().minimize().catch(() => {});
  };

  const handleClose = () => {
    if (!isTauriRuntime()) return;
    void getCurrentWindow().close().catch(() => {});
  };

  return (
    <header
      className="h-9 flex-none flex items-center select-none z-40"
      style={{
        background: "var(--bg-lowest)",
        borderBottom: "var(--border-width) solid var(--border-subtle)",
      }}
      onDoubleClick={(e) => {
        if ((e.target as HTMLElement).closest("button")) return;
        handleToggleMaximize();
      }}
    >
      {/* Left brand cluster + drag region */}
      <div
        data-tauri-drag-region
        className="flex items-center gap-2 pl-3 pr-4 h-full flex-none cursor-default"
      >
        <img
          src={brandIcon}
          alt="Battlemage Unified"
          className="w-[18px] h-[18px] object-contain pointer-events-none flex-none"
        />
        <span
          data-tauri-drag-region
          className="text-[12.5px] font-semibold tracking-tight whitespace-nowrap"
          style={{ color: "var(--text-primary)" }}
        >
          Battlemage Unified
        </span>
        <span
          data-tauri-drag-region
          className="mono-sm px-1.5 py-px rounded text-[10.5px] whitespace-nowrap"
          style={{
            background: "var(--bg-low)",
            border: "var(--border-width) solid var(--border-subtle)",
            color: "var(--text-muted)",
          }}
        >
          v{version}
        </span>
      </div>

      {/* Generous left drag filler */}
      <div data-tauri-drag-region className="flex-1 min-w-[24px] h-full" />

      {/* Semantic focusable Command Palette trigger */}
      <button
        type="button"
        aria-keyshortcuts="Control+K"
        aria-label="Open command palette"
        onClick={onOpenPalette}
        className="flex items-center justify-between gap-3 w-[320px] max-w-[38vw] h-[25px] px-2.5 rounded-md cursor-pointer flex-none transition-colors duration-100"
        style={{
          background: "var(--bg-low)",
          border: "var(--border-width) solid var(--border-default)",
          color: "var(--text-muted)",
        }}
      >
        <span className="flex items-center gap-2 min-w-0 text-[12px]">
          <Search size={13} className="flex-none opacity-75" />
          <span className="truncate">Jump to page, action, or setting…</span>
        </span>
        <kbd
          className="mono-sm text-[10px] px-1.5 py-px rounded flex-none"
          style={{
            background: "var(--bg-high)",
            border: "var(--border-width) solid var(--border-subtle)",
            color: "var(--text-muted)",
          }}
        >
          Ctrl+K
        </kbd>
      </button>

      {/* Generous right drag filler */}
      <div data-tauri-drag-region className="flex-1 min-w-[24px] h-full" />

      {/* Native Windows 11 flush caption buttons (46x36px, #C42B1C hover on Close) */}
      <div className="flex items-center flex-none h-full pr-0">
        <button
          type="button"
          className="l-caption-btn"
          aria-label="Minimize window"
          onClick={handleMinimize}
        >
          <Minus size={14} strokeWidth={1.6} />
        </button>
        <button
          type="button"
          className="l-caption-btn"
          aria-label={maximized ? "Restore window" : "Maximize window"}
          onClick={handleToggleMaximize}
        >
          {maximized ? (
            <Copy size={11} strokeWidth={1.7} />
          ) : (
            <Square size={11} strokeWidth={1.6} />
          )}
        </button>
        <button
          type="button"
          className="l-caption-btn l-caption-close"
          aria-label="Close window"
          onClick={handleClose}
        >
          <X size={14} strokeWidth={1.6} />
        </button>
      </div>
    </header>
  );
}

/**
 * Deterministic single-layer Escape dismissal coordinator.
 *
 * Ensures pressing `Escape` dismisses strictly ONE (the top-most active) overlay
 * layer per keypress, honoring priority tiers and LIFO stack order within a tier.
 * Pure TypeScript (zero React/DOM-only top-level assumptions) so Node tests can
 * exercise nested modal/palette/drawer/wizard sequences directly.
 */

export const ESCAPE_PRIORITY = {
  POPOVER: 60,
  MODAL: 70,
  PALETTE: 80,
  DIALOG: 90,
  CAPTURE: 100,
} as const;

export interface EscapeKeyEventLike {
  key: string;
  defaultPrevented: boolean;
  repeat?: boolean;
  isComposing?: boolean;
  keyCode?: number;
  preventDefault(): void;
  stopPropagation?(): void;
  stopImmediatePropagation?(): void;
}

export interface EscapeLayerOptions {
  priority?: number;
  enabled?: () => boolean;
  blocked?: () => boolean;
}

interface EscapeLayerRecord {
  id: string;
  priority: number;
  order: number;
  onDismiss: () => void;
  enabled?: () => boolean;
  blocked?: () => boolean;
}

export interface EscapeEventTarget {
  addEventListener(type: string, listener: (e: unknown) => void, options?: boolean | AddEventListenerOptions): void;
  removeEventListener(type: string, listener: (e: unknown) => void, options?: boolean | EventListenerOptions): void;
}

export interface EscapeCoordinator {
  register(id: string, onDismiss: () => void, options?: EscapeLayerOptions): () => void;
  handleKeyDown(event: EscapeKeyEventLike): boolean;
  dismissTop(): boolean;
  topId(): string | null;
  size(): number;
  dispose(): void;
}

export function createEscapeCoordinator(target?: EscapeEventTarget | null): EscapeCoordinator {
  const layers: EscapeLayerRecord[] = [];
  let nextOrder = 1;
  let attached = false;

  const pickTop = (): EscapeLayerRecord | null => {
    let best: EscapeLayerRecord | null = null;
    for (const entry of layers) {
      if (entry.enabled && !entry.enabled()) continue;
      if (
        best === null ||
        entry.priority > best.priority ||
        (entry.priority === best.priority && entry.order > best.order)
      ) {
        best = entry;
      }
    }
    return best;
  };

  const handleKeyDown = (event: EscapeKeyEventLike): boolean => {
    if (
      event.key !== "Escape" ||
      event.defaultPrevented ||
      event.isComposing ||
      event.keyCode === 229
    ) {
      return false;
    }
    const top = pickTop();
    if (!top) {
      return false;
    }
    event.preventDefault();
    event.stopPropagation?.();
    event.stopImmediatePropagation?.();
    if (event.repeat) {
      return false;
    }
    if (top.blocked?.()) {
      return true;
    }
    top.onDismiss();
    return true;
  };

  const domListener = (raw: unknown) => {
    handleKeyDown(raw as EscapeKeyEventLike);
  };

  const attachIfNeeded = () => {
    if (target && !attached && layers.length > 0) {
      target.addEventListener("keydown", domListener, true);
      attached = true;
    }
  };

  const detachIfEmpty = () => {
    if (target && attached && layers.length === 0) {
      target.removeEventListener("keydown", domListener, true);
      attached = false;
    }
  };

  return {
    register(id: string, onDismiss: () => void, options?: EscapeLayerOptions): () => void {
      const record: EscapeLayerRecord = {
        id,
        priority: options?.priority ?? ESCAPE_PRIORITY.MODAL,
        order: nextOrder++,
        onDismiss,
        enabled: options?.enabled,
        blocked: options?.blocked,
      };
      layers.push(record);
      attachIfNeeded();
      let active = true;
      return () => {
        if (!active) return;
        active = false;
        const idx = layers.indexOf(record);
        if (idx >= 0) {
          layers.splice(idx, 1);
        }
        detachIfEmpty();
      };
    },
    handleKeyDown,
    dismissTop(): boolean {
      const top = pickTop();
      if (!top || top.blocked?.()) return false;
      top.onDismiss();
      return true;
    },
    topId(): string | null {
      return pickTop()?.id ?? null;
    },
    size(): number {
      return layers.length;
    },
    dispose(): void {
      layers.length = 0;
      detachIfEmpty();
    },
  };
}

export const escapeCoordinator: EscapeCoordinator = createEscapeCoordinator(
  typeof window !== "undefined" ? (window as unknown as EscapeEventTarget) : null,
);

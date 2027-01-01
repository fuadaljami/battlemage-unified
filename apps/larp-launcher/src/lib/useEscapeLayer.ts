import { useEffect, useRef } from "react";
import { ESCAPE_PRIORITY, escapeCoordinator } from "./escapeLayer";

export function useEscapeLayer(
  id: string,
  active: boolean,
  onDismiss: () => void,
  priority: number = ESCAPE_PRIORITY.MODAL,
  enabled?: () => boolean,
  blocked?: () => boolean,
): void {
  const dismissRef = useRef(onDismiss);
  dismissRef.current = onDismiss;
  const enabledRef = useRef(enabled);
  enabledRef.current = enabled;
  const blockedRef = useRef(blocked);
  blockedRef.current = blocked;

  useEffect(() => {
    if (!active) return;
    return escapeCoordinator.register(id, () => dismissRef.current(), {
      priority,
      enabled: () => (enabledRef.current ? enabledRef.current() : true),
      blocked: () => (blockedRef.current ? blockedRef.current() : false),
    });
  }, [id, active, priority]);
}

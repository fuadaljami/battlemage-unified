import type { HardwareInfo, LaunchPrefs } from "../ipc-contract.ts";

/**
 * Discrete 8 GB Intel Arc Alchemist (Xe-HPG, 0x56xx, <= 9216 MiB VRAM, non-UMA)
 * defaults to Lite RT (`LARP_RT=gi`) when `launch.liteRt` is unset.
 * Battlemage (B580/B570), Lunar Lake (UMA), A770 16 GB, NVIDIA, and AMD stay Full RT.
 */
export function defaultLiteRtForHardware(hw: HardwareInfo | null | undefined): boolean {
  if (!hw) return false;
  const isAlchemist = hw.vendorId === 0x8086 && (hw.deviceId & 0xff00) === 0x5600;
  return isAlchemist && !hw.isUma && hw.vramMb > 0 && hw.vramMb <= 9216;
}

export function effectiveLiteRt(
  launch: Pick<LaunchPrefs, "liteRt"> | null | undefined,
  hw: HardwareInfo | null | undefined,
): boolean {
  if (typeof launch?.liteRt === "boolean") {
    return launch.liteRt;
  }
  return defaultLiteRtForHardware(hw);
}

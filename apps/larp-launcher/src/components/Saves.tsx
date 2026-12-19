import { useEffect, useState } from "react";
import { open, save as saveDialog } from "@tauri-apps/plugin-dialog";
import {
  CheckCircle2,
  Download,
  FolderOpen,
  Plus,
  RefreshCw,
  RotateCcw,
  ShieldAlert,
  ShieldCheck,
  Trash2,
  Upload,
} from "lucide-react";
import { useLauncher } from "../context";
import { ipc, type SaveSlotInfo, type SnapshotInfo } from "../ipc-contract";
import { errText, fmtBytes, fmtEpoch, fmtKb } from "../lib/format";
import type { UiKey, UiTranslateFn } from "../lib/i18n";
import { Card, Modal } from "./ui";

export function ProfilesPanel() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [newName, setNewName] = useState("");
  const [busy, setBusy] = useState(false);

  const create = async () => {
    const name = newName.trim();
    if (!name) return;
    setBusy(true);
    try {
      const profiles = await ipc.createProfile(name);
      ctx.setProfiles(profiles);
      setNewName("");
      ctx.notify(uiT("saves.profileCreated", { name }));
      await ctx.refreshSaves();
    } catch (e) {
      ctx.notify(uiT("saves.profileCreateFailed", { error: errText(e) }));
    } finally {
      setBusy(false);
    }
  };

  const switchTo = async (name: string) => {
    if (ctx.disabled || name === ctx.state?.activeProfile) return;
    setBusy(true);
    try {
      const r = await ipc.switchProfile(name);
      ctx.setProfiles(r.profiles);
      ctx.setSlots(r.slots);
      void ctx.refreshBootstrap();
      ctx.notify(
        r.backupSnapshotId
          ? uiT("saves.profileSwitchedBackup", { name: r.activeProfile, id: r.backupSnapshotId })
          : uiT("saves.profileSwitched", { name: r.activeProfile })
      );
    } catch (e) {
      ctx.notify(uiT("saves.profileSwitchFailed", { error: errText(e) }));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Card
      title={uiT("saves.profilesTitle")}
      subtitle={uiT("saves.profilesSub")}
      right={
        <div className="flex gap-2">
          <input
            className="l-input w-36"
            placeholder={uiT("saves.newProfilePlaceholder")}
            value={newName}
            disabled={ctx.disabled || busy}
            onChange={(e) => setNewName(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void create();
            }}
            aria-label={uiT("saves.newProfilePlaceholder")}
          />
          <button
            type="button"
            className="l-btn"
            disabled={ctx.disabled || busy || !newName.trim()}
            onClick={() => void create()}
          >
            <Plus size={14} /> {uiT("saves.newProfileBtn")}
          </button>
        </div>
      }
    >
      {ctx.profiles.length === 0 ? (
        ctx.extrasStatus.saves === "loading" ? (
          <div className="flex flex-col gap-2 py-1" aria-busy="true">
            <span className="l-skeleton h-4 w-44" aria-hidden="true" />
            <p className="text-xs" style={{ color: "var(--text-muted)" }}>
              {uiT("saves.scanningProfiles")}
            </p>
          </div>
        ) : (
          <p className="text-sm" style={{ color: "var(--text-muted)" }}>
            {uiT("saves.noProfiles")}
          </p>
        )
      ) : (
        <ul className="flex flex-col gap-2">
          {ctx.profiles.map((p) => (
            <li
              key={p.name}
              className="flex items-center justify-between gap-3 l-card-2 px-3 py-2"
            >
              <div className="min-w-0">
                <span className="font-semibold">{p.name}</span>{" "}
                {p.active && (
                  <span
                    className="l-badge"
                    style={{ color: "var(--accent-text)", background: "var(--accent)", borderColor: "var(--accent)" }}
                  >
                    {uiT("saves.inUse")}
                  </span>
                )}
                <div className="text-xs" style={{ color: "var(--text-muted)" }}>
                  {p.slotCount === 1
                    ? uiT("saves.profileMetaOne", { date: fmtEpoch(p.lastModifiedEpoch, ctx.resolvedLocale) })
                    : uiT("saves.profileMeta", { count: p.slotCount, date: fmtEpoch(p.lastModifiedEpoch, ctx.resolvedLocale) })}
                </div>
              </div>
              {!p.active && (
                <button
                  type="button"
                  className="l-btn"
                  disabled={ctx.disabled || busy}
                  onClick={() => void switchTo(p.name)}
                >
                  {uiT("saves.switchBtn")}
                </button>
              )}
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}

function friendlySaveLabel(s: SaveSlotInfo, uiT: UiTranslateFn, sarcIndex?: number): string {
  const lower = s.containerName.toLowerCase();
  if (lower === "player") return uiT("saves.labelPlayer");
  if (s.isSarc || lower.startsWith("sarc")) {
    const slotMatch = (s.label || s.containerName).match(/\d+/);
    const num = sarcIndex != null ? sarcIndex + 1 : slotMatch ? Number(slotMatch[0]) + 1 : null;
    const prefix = num != null ? `Slot ${String(num).padStart(2, "0")} · ` : "";
    return `${prefix}${uiT("saves.labelSarc")}`;
  }
  if (lower === "settingsprofilesettings") return uiT("saves.labelSettings");
  return s.label || s.displayName || s.containerName;
}

export function SaveSlotsPanel() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [busy, setBusy] = useState(false);

  const importZip = async () => {
    try {
      const picked = await open({
        multiple: false,
        filters: [{ name: uiT("saves.dialogSaveZip"), extensions: ["zip"] }],
      });
      if (!picked || Array.isArray(picked)) return;
      setBusy(true);
      const r = await ipc.importSavesZip(picked);
      ctx.notify(
        r.backupSnapshotId
          ? uiT("saves.importedZipBackup", {
              files: r.importedFiles,
              slots: r.slotsFound,
              size: fmtBytes(r.totalBytes),
              id: r.backupSnapshotId,
            })
          : uiT("saves.importedZip", {
              files: r.importedFiles,
              slots: r.slotsFound,
              size: fmtBytes(r.totalBytes),
            })
      );
      await ctx.refreshSaves();
    } catch (e) {
      ctx.notify(uiT("saves.importZipFailed", { error: errText(e) }));
    } finally {
      setBusy(false);
    }
  };

  const importFolder = async () => {
    try {
      const picked = await open({ directory: true, multiple: false });
      if (!picked || Array.isArray(picked)) return;
      setBusy(true);
      const r = await ipc.importSavesFolder(picked);
      ctx.notify(
        uiT("saves.importedFolder", {
          files: r.importedFiles,
          slots: r.slotsFound,
          size: fmtBytes(r.totalBytes),
        })
      );
      await ctx.refreshSaves();
    } catch (e) {
      ctx.notify(uiT("saves.importFolderFailed", { error: errText(e) }));
    } finally {
      setBusy(false);
    }
  };

  const exportZip = async () => {
    try {
      const dest = await saveDialog({ filters: [{ name: uiT("saves.dialogSaveZip"), extensions: ["zip"] }] });
      if (!dest) return;
      setBusy(true);
      const r = await ipc.exportSavesZip(dest);
      ctx.notify(uiT("saves.exportedZip", { files: r.fileCount, size: fmtBytes(r.totalBytes), dest }));
    } catch (e) {
      ctx.notify(uiT("saves.exportZipFailed", { error: errText(e) }));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Card
      title={uiT("saves.filesTitle")}
      subtitle={uiT("saves.filesSub")}
    >
      <div className="flex items-center gap-1.5 flex-wrap mb-3">
        <button type="button" className="l-btn !min-h-[28px] !px-2.5 text-[12px]" disabled={busy} onClick={() => void ctx.refreshSaves()}>
          <RefreshCw size={13} /> {uiT("common.refresh")}
        </button>
        <button type="button" className="l-btn !min-h-[28px] !px-2.5 text-[12px]" disabled={ctx.disabled || busy} onClick={() => void importZip()}>
          <Upload size={13} /> {uiT("saves.importZipBtn")}
        </button>
        <button type="button" className="l-btn !min-h-[28px] !px-2.5 text-[12px]" disabled={ctx.disabled || busy} onClick={() => void importFolder()}>
          <FolderOpen size={13} /> {uiT("saves.importFolderBtn")}
        </button>
        <button type="button" className="l-btn !min-h-[28px] !px-2.5 text-[12px]" disabled={ctx.disabled || busy} onClick={() => void exportZip()}>
          <Download size={13} /> {uiT("saves.exportZipBtn")}
        </button>
      </div>
      {ctx.slots.length === 0 ? (
        ctx.extrasStatus.saves === "loading" ? (
          <div className="flex flex-col gap-2 py-1" aria-busy="true">
            <span className="l-skeleton h-4 w-56 max-w-full" aria-hidden="true" />
            <span className="l-skeleton h-3 w-40" aria-hidden="true" />
            <p className="text-xs" style={{ color: "var(--text-muted)" }}>
              {uiT("saves.scanningSlots")}
            </p>
          </div>
        ) : (
          <p className="text-sm" style={{ color: "var(--text-muted)" }}>
            {uiT("saves.noSlots")}
          </p>
        )
      ) : (
        <ul className="flex flex-col l-divide-y">
          {(() => {
            let sarcCounter = 0;
            return ctx.slots.map((s) => {
              const isSarcSlot = s.isSarc || s.containerName.toLowerCase().startsWith("sarc");
              const idx = isSarcSlot ? sarcCounter++ : undefined;
              return (
                <li key={`${s.xuid}:${s.scid}:${s.containerName}`} className="py-2.5 flex items-start justify-between gap-3">
                  <div className="min-w-0 flex-1">
                    <div className="font-semibold text-[13px] truncate">
                      {friendlySaveLabel(s, uiT, idx)}
                    </div>
                    <details className="mt-0.5">
                      <summary
                        className="mono-sm text-[11px] cursor-pointer select-none inline-block hover:underline truncate max-w-full"
                        style={{ color: "var(--text-muted)" }}
                      >
                        {s.containerName}
                      </summary>
                      <div className="text-xs tnum mt-1 break-all leading-relaxed" style={{ color: "var(--text-faint)" }}>
                        {s.isSarc ? "SARC · " : ""}
                        {s.containerName} · v{s.version} · {s.xuid}/{s.scid}
                        {s.containerDir ? ` · ${s.containerDir}` : ""}
                      </div>
                    </details>
                  </div>
                  <div className="text-right flex-none">
                    <div className="tnum text-[13px] font-semibold">{fmtKb(s.sizeKib)}</div>
                    <div className="text-xs tnum" style={{ color: "var(--text-muted)" }}>
                      {fmtEpoch(s.modifiedEpoch, ctx.resolvedLocale)}
                    </div>
                  </div>
                </li>
              );
            });
          })()}
        </ul>
      )}
    </Card>
  );
}

const TRIGGER_LABEL_KEYS: Record<string, UiKey> = {
  before_launch: "saves.triggerBeforeLaunch",
  "before-launch": "saves.triggerBeforeLaunch",
  live_commit: "saves.triggerLiveCommit",
  "live-commit": "saves.triggerLiveCommit",
  after_clean_exit: "saves.triggerAfterCleanExit",
  "after-clean-exit": "saves.triggerAfterCleanExit",
  manual: "saves.triggerManual",
  Manual: "saves.triggerManual",
  before_import: "saves.triggerPreImport",
  "pre-import": "saves.triggerPreImport",
  profile_switch: "saves.triggerPreProfileSwitch",
  "pre-profile-switch": "saves.triggerPreProfileSwitch",
  before_restore: "saves.triggerPreRestore",
  "pre-restore": "saves.triggerPreRestore",
};

const TRIGGER_LABELS_FALLBACK: Record<string, string> = {
  before_launch: "Before starting the game",
  "before-launch": "Before starting the game",
  live_commit: "Automatic backup",
  "live-commit": "Automatic backup",
  after_clean_exit: "After closing the game",
  "after-clean-exit": "After closing the game",
  manual: "Manual backup",
  Manual: "Manual backup",
  before_import: "Before importing saves",
  "pre-import": "Before importing saves",
  profile_switch: "Before switching profiles",
  "pre-profile-switch": "Before switching profiles",
  before_restore: "Before restoring saves",
  "pre-restore": "Before restoring saves",
};

export function triggerLabel(trigger: string, uiT?: UiTranslateFn): string {
  const key = TRIGGER_LABEL_KEYS[trigger];
  if (key && uiT) return uiT(key);
  return TRIGGER_LABELS_FALLBACK[trigger] ?? trigger;
}

const AUTO_SNAPSHOT_KEEP_LIMIT = 20;
const PAGE_SIZE = 20;

function isAutoSnapshotTrigger(trigger: string): boolean {
  const norm = trigger.trim().toLowerCase().replaceAll("-", "_");
  return norm === "live_commit" || norm === "before_launch" || norm === "after_clean_exit";
}

export function SnapshotsPanel() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [busyId, setBusyId] = useState<string | null>(null);
  const [restoreTarget, setRestoreTarget] = useState<SnapshotInfo | null>(null);
  const [verifyMsg, setVerifyMsg] = useState<{ ok: boolean; snapshotId: string; message: string } | null>(null);
  const [verifiedIds, setVerifiedIds] = useState<string[]>([]);
  const [filterKind, setFilterKind] = useState<"all" | "manual" | "auto">("all");
  const [search, setSearch] = useState("");
  const [visibleCount, setVisibleCount] = useState(PAGE_SIZE);

  useEffect(() => {
    setVerifyMsg(null);
    setVisibleCount(PAGE_SIZE);
  }, [ctx.state?.activeProfile]);

  useEffect(() => {
    setVisibleCount(PAGE_SIZE);
  }, [filterKind, search]);

  const autoCount = ctx.snapshots.filter((s) => isAutoSnapshotTrigger(s.trigger)).length;
  const excessAutoCount = Math.max(0, autoCount - AUTO_SNAPSHOT_KEEP_LIMIT);

  const pruneAuto = async () => {
    setBusyId("prune");
    try {
      const removed = await ipc.pruneOldAutoSnapshots();
      ctx.notify(
        removed > 0
          ? `Pruned ${removed} old automatic backup(s). Kept newest ${AUTO_SNAPSHOT_KEEP_LIMIT} and all manual/import/restore backups.`
          : "No old automatic backups to prune.",
      );
      await ctx.refreshSaves();
    } catch (e) {
      ctx.notify(`Prune failed: ${errText(e)}`);
    } finally {
      setBusyId(null);
    }
  };

  const manual = async () => {
    setBusyId("manual");
    try {
      const s = await ipc.createManualSnapshot(null);
      if (s) {
        ctx.notify(uiT("saves.snapshotCreated", { id: s.id }));
      } else {
        ctx.notify(uiT("saves.noSavesToBackup"));
      }
      await ctx.refreshSaves();
    } catch (e) {
      ctx.notify(uiT("saves.manualSnapshotFailed", { error: errText(e) }));
    } finally {
      setBusyId(null);
    }
  };

  const verify = async (s: SnapshotInfo) => {
    setBusyId(s.id);
    try {
      const r = await ipc.verifySnapshot(s.id);
      if (r.ok) {
        setVerifiedIds((prev) => (prev.includes(s.id) ? prev : [...prev, s.id]));
      }
      setVerifyMsg({
        ok: r.ok,
        snapshotId: s.id,
        message: r.ok
          ? uiT("saves.verifyOk", { id: s.id, files: r.checkedFiles })
          : uiT("saves.verifyFail", {
              id: s.id,
              missing: r.missingFiles.join(", "),
              mismatched: r.mismatchedFiles.join(", "),
              unexpected: r.unexpectedFiles.join(", "),
            }),
      });
    } catch (e) {
      setVerifyMsg({
        ok: false,
        snapshotId: s.id,
        message: uiT("saves.verifyFailed", { id: s.id, error: errText(e) }),
      });
    } finally {
      setBusyId(null);
    }
  };

  const filteredSnapshots = ctx.snapshots.filter((s) => {
    const isManual = s.trigger.toLowerCase() === "manual";
    if (filterKind === "manual" && !isManual) return false;
    if (filterKind === "auto" && isManual) return false;
    const q = search.trim().toLowerCase();
    if (!q) return true;
    return (
      s.id.toLowerCase().includes(q) ||
      s.trigger.toLowerCase().includes(q) ||
      triggerLabel(s.trigger, uiT).toLowerCase().includes(q)
    );
  });

  const lastVerifiedSnap = ctx.snapshots.find((s) => verifiedIds.includes(s.id)) ?? null;

  const doRestore = async () => {
    if (!restoreTarget) return;
    const target = restoreTarget;
    setRestoreTarget(null);
    setVerifyMsg(null);
    setBusyId(target.id);
    try {
      const r = await ipc.restoreSnapshot(target.id);
      ctx.notify(
        r.backupSnapshotId
          ? uiT("saves.restoredBackup", {
              containers: r.restoredContainers,
              files: r.restoredFiles,
              id: r.backupSnapshotId,
            })
          : uiT("saves.restored", {
              containers: r.restoredContainers,
              files: r.restoredFiles,
            })
      );
      await ctx.refreshSaves();
    } catch (e) {
      ctx.notify(uiT("saves.restoreFailed", { error: errText(e) }));
    } finally {
      setBusyId(null);
    }
  };

  return (
    <>
      <Card
        title={uiT("saves.historyTitle")}
        subtitle="SHA-256 checked before restore; current saves backed up first."
        right={
          <>
            {excessAutoCount > 0 && (
              <button
                type="button"
                className="l-btn"
                disabled={busyId !== null}
                title={`Keep newest ${AUTO_SNAPSHOT_KEEP_LIMIT} automatic backups; never deletes manual, import, or restore backups`}
                onClick={() => void pruneAuto()}
              >
                <Trash2 size={14} /> Prune old auto ({excessAutoCount})
              </button>
            )}
            <button type="button" className="l-btn" disabled={ctx.disabled || busyId !== null} onClick={() => void manual()}>
              <Plus size={14} /> {uiT("saves.manualSnapshotBtn")}
            </button>
            <button type="button" className="l-btn" disabled={busyId !== null} onClick={() => void ctx.refreshSaves()}>
              <RefreshCw size={14} /> {uiT("common.refresh")}
            </button>
          </>
        }
      >
        {verifyMsg && (
          <div
            className="rounded-lg px-3.5 py-2.5 text-[12.5px] mb-3 flex items-center justify-between gap-3 flex-wrap"
            style={{
              background: verifyMsg.ok ? "var(--ok-soft)" : "var(--danger-soft)",
              border: `1px solid ${verifyMsg.ok ? "var(--ok-line)" : "var(--danger-line)"}`,
              color: verifyMsg.ok ? "var(--ok)" : "var(--danger)",
            }}
          >
            <div className="flex gap-2 items-start min-w-0 flex-1">
              {verifyMsg.ok ? (
                <ShieldCheck size={16} className="flex-none mt-0.5" />
              ) : (
                <ShieldAlert size={16} className="flex-none mt-0.5" />
              )}
              <div className="min-w-0">
                {!verifyMsg.ok && <div className="font-semibold">Hash Mismatch</div>}
                <span>{verifyMsg.message}</span>
              </div>
            </div>
            {!verifyMsg.ok && lastVerifiedSnap && (
              <button
                type="button"
                className="l-btn l-btn-danger flex-none"
                disabled={ctx.disabled || busyId !== null}
                onClick={() => setRestoreTarget(lastVerifiedSnap)}
              >
                <RotateCcw size={13} /> Restore Last Verified
              </button>
            )}
          </div>
        )}

        {/* Compact Filter Bar (All | Manual | Auto + search) */}
        {ctx.snapshots.length > 0 && (
          <div className="flex items-center justify-between gap-3 mb-3 flex-wrap">
            <div className="l-seg" role="group" aria-label="Filter backup snapshots">
              {(["all", "manual", "auto"] as const).map((kind) => (
                <button
                  key={kind}
                  type="button"
                  className={`l-seg-btn ${filterKind === kind ? "l-seg-btn-active" : ""}`}
                  aria-pressed={filterKind === kind}
                  onClick={() => setFilterKind(kind)}
                >
                  {kind === "all" ? "All" : kind === "manual" ? "Manual" : "Auto"}
                </button>
              ))}
            </div>
            <input
              type="text"
              className="l-input w-56 max-w-full text-[12px]"
              placeholder="Search snapshots…"
              aria-label="Search backup snapshots"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
            />
          </div>
        )}

        {ctx.snapshots.length === 0 ? (
          ctx.extrasStatus.saves === "loading" ? (
            <div className="flex flex-col gap-2 py-1" aria-busy="true">
              <span className="l-skeleton h-4 w-52 max-w-full" aria-hidden="true" />
              <p className="text-xs" style={{ color: "var(--text-muted)" }}>
                {uiT("saves.scanningHistory")}
              </p>
            </div>
          ) : (
            <p className="text-sm" style={{ color: "var(--text-muted)" }}>
              {uiT("saves.noSnapshots")}
            </p>
          )
        ) : filteredSnapshots.length === 0 ? (
          <p className="text-xs py-2" style={{ color: "var(--text-muted)" }}>
            No snapshots match your filter.
          </p>
        ) : (
          <>
            <ul className="flex flex-col l-divide-y">
              {filteredSnapshots.slice(0, visibleCount).map((s) => (
                <li key={s.id} className="py-2.5 flex items-start justify-between gap-3 flex-wrap">
                  <div className="min-w-0">
                    <div className="font-semibold text-[13px]">
                      {triggerLabel(s.trigger, uiT)}
                      <span className="tnum font-normal ml-2" style={{ color: "var(--text-muted)" }}>
                        {fmtEpoch(s.createdEpoch, ctx.resolvedLocale)}
                      </span>
                    </div>
                    <div className="text-xs truncate" style={{ color: "var(--text-muted)" }}>
                      {uiT("saves.snapshotMeta", { id: s.id, files: s.fileCount, size: fmtBytes(s.totalBytes) })}
                    </div>
                  </div>
                  <div className="flex gap-2 flex-none">
                    <button
                      type="button"
                      className="l-btn"
                      disabled={busyId !== null}
                      onClick={() => void verify(s)}
                    >
                      <CheckCircle2 size={14} /> {uiT("saves.verifyBtn")}
                    </button>
                    <button
                      type="button"
                      className="l-btn"
                      disabled={ctx.disabled || busyId !== null}
                      onClick={() => setRestoreTarget(s)}
                    >
                      <RotateCcw size={14} /> {uiT("saves.restoreBtn")}
                    </button>
                  </div>
                </li>
              ))}
            </ul>
            {filteredSnapshots.length > visibleCount && (
              <div className="flex items-center justify-between gap-2 pt-3 mt-1 border-t flex-wrap" style={{ borderColor: "var(--border-subtle)" }}>
                <span className="text-xs" style={{ color: "var(--text-muted)" }}>
                  Showing {visibleCount} of {filteredSnapshots.length} snapshot(s)
                </span>
                <div className="flex items-center gap-2">
                  <button
                    type="button"
                    className="l-btn !min-h-[28px] text-xs"
                    onClick={() => setVisibleCount((c) => c + PAGE_SIZE)}
                  >
                    Show {Math.min(PAGE_SIZE, filteredSnapshots.length - visibleCount)} more
                  </button>
                  <button
                    type="button"
                    className="l-btn l-btn-ghost !min-h-[28px] text-xs"
                    onClick={() => setVisibleCount(filteredSnapshots.length)}
                  >
                    Show all
                  </button>
                </div>
              </div>
            )}
          </>
        )}
      </Card>

      {restoreTarget && (
        <Modal title={uiT("saves.restoreModalTitle")} onClose={() => setRestoreTarget(null)}>
          <p className="text-sm leading-relaxed">
            {uiT("saves.restoreModalBody", {
              trigger: triggerLabel(restoreTarget.trigger, uiT),
              id: restoreTarget.id,
              date: fmtEpoch(restoreTarget.createdEpoch, ctx.resolvedLocale),
            })}
          </p>
          <div className="flex gap-2 justify-end mt-5">
            <button type="button" className="l-btn" onClick={() => setRestoreTarget(null)}>
              {uiT("common.cancel")}
            </button>
            <button type="button" className="l-btn l-btn-danger" onClick={() => void doRestore()}>
              {uiT("saves.restoreConfirmBtn")}
            </button>
          </div>
        </Modal>
      )}
    </>
  );
}

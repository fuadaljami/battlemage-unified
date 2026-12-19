import { useLauncher } from "../context";
import { ProfilesPanel, SaveSlotsPanel, SnapshotsPanel } from "../components/Saves";

export default function SavesPage() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  return (
    <div className="flex flex-col gap-4 max-w-[1280px]">
      <div>
        <h1 className="text-[22px] font-bold tracking-tight">Saves &amp; Backups</h1>
        <p className="text-[12.5px] mt-0.5" style={{ color: "var(--text-muted)" }}>
          {ctx.disabled ? uiT("saves.pageSubLocked") : uiT("saves.pageSub")}
        </p>
      </div>
      <ProfilesPanel />
      <SaveSlotsPanel />
      <SnapshotsPanel />
    </div>
  );
}

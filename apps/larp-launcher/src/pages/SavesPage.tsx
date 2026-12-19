import { useLauncher } from "../context";
import { ProfilesPanel, SaveSlotsPanel, SnapshotsPanel } from "../components/Saves";

export default function SavesPage() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  return (
    <div className="flex flex-col gap-4 max-w-[1360px]">
      <div>
        <h1 className="text-[22px] font-bold tracking-tight">Saves &amp; Backups</h1>
        <p className="text-[12.5px] mt-0.5" style={{ color: "var(--text-muted)" }}>
          {ctx.disabled ? uiT("saves.pageSubLocked") : uiT("saves.pageSub")}
        </p>
      </div>
      <ProfilesPanel />
      <div className="grid grid-cols-1 lg:grid-cols-12 gap-4 items-start">
        <div className="lg:col-span-5 min-w-0 lg:sticky lg:top-0">
          <SaveSlotsPanel />
        </div>
        <div className="lg:col-span-7 min-w-0">
          <SnapshotsPanel />
        </div>
      </div>
    </div>
  );
}

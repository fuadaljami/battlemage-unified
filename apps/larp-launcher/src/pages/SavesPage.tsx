import { useLauncher } from "../context";
import { ProfilesPanel, SaveSlotsPanel, SnapshotsPanel } from "../components/Saves";

export default function SavesPage() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  return (
    <div className="flex flex-col gap-4">
      <div>
        <h2 className="text-2xl font-black">{uiT("saves.pageTitle")}</h2>
        <p className="text-sm mt-1" style={{ color: "var(--text-muted)" }}>
          {ctx.disabled ? uiT("saves.pageSubLocked") : uiT("saves.pageSub")}
        </p>
      </div>
      <ProfilesPanel />
      <SaveSlotsPanel />
      <SnapshotsPanel />
    </div>
  );
}

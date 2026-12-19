import { Activity } from "lucide-react";
import { useLauncher } from "../context";

/** Shell placeholder replaced in Commit 3 with full visual chart & comparator. */
export default function BenchmarkPage() {
  const ctx = useLauncher();
  return (
    <div className="flex flex-col gap-4">
      <h1 className="text-[22px] font-bold tracking-tight flex items-center gap-2">
        <Activity size={20} style={{ color: "var(--accent-2)" }} /> Benchmark
      </h1>
      <p className="text-xs" style={{ color: "var(--text-muted)" }}>
        {ctx.benchReports.length} report(s) loaded from logs/bench-results/.
      </p>
    </div>
  );
}

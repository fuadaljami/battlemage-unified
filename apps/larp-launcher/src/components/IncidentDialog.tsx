import { useLauncher } from "../context";
import { useEffect, useRef, useState } from "react";
import { ipc } from "../ipc-contract";
import { errText, fmtBytes } from "../lib/format";
import { ESCAPE_PRIORITY } from "../lib/escapeLayer";
import { useEscapeLayer } from "../lib/useEscapeLayer";

const symptoms = ["Crashed or froze", "Graphics look wrong", "Low FPS / stutter", "Won't start", "Other problem"];
const event = "launcher:incident";

export function openIncident(crashed = false) {
  window.dispatchEvent(new CustomEvent(event, { detail: crashed }));
}

export function IncidentDialog() {
  const ctx = useLauncher();
  const dialog = useRef<HTMLDialogElement>(null);
  const genRef = useRef(0);
  const [symptom, select] = useState("");
  const [preview, setPreview] = useState<Awaited<ReturnType<typeof ipc.previewReport>>>();
  const [note, setNote] = useState("");
  const [shot, setShot] = useState(false);
  const [metrics, setMetrics] = useState(false);
  const [message, setMessage] = useState("");
  const [saved, setSaved] = useState("");
  const [busy, setBusy] = useState(false);
  const [open, setOpen] = useState(false);

  useEscapeLayer(
    "incident-dialog",
    open,
    () => {
      dialog.current?.close();
    },
    ESCAPE_PRIORITY.DIALOG,
  );

  useEffect(() => {
    const onOpen = (e: Event) => {
      genRef.current += 1;
      setNote("");
      setMessage("");
      setSaved("");
      select((e as CustomEvent<boolean>).detail ? symptoms[0] : "");
      if (dialog.current && !dialog.current.open) {
        dialog.current.showModal();
      }
      setOpen(true);
    };
    window.addEventListener(event, onOpen);
    return () => window.removeEventListener(event, onOpen);
  }, []);

  useEffect(() => {
    genRef.current += 1;
    setPreview(undefined);
    setSaved("");
    setShot(false);
    setMetrics(false);
    setMessage("");
    if (!symptom) return;
    let live = true;
    setBusy(true);
    const timer = window.setTimeout(() => {
      if (live) setMessage("System check timed out. Preparing local files…");
    }, 3000);
    ipc.previewReport(symptom).then(p => {
      if (live) { setPreview(p); setMessage(""); }
    }).catch(e => { if (live) setMessage(errText(e)); }).finally(() => {
      window.clearTimeout(timer);
      if (live) setBusy(false);
    });
    return () => { live = false; window.clearTimeout(timer); };
  }, [symptom]);

  const apply = async (id: string) => {
    const gen = genRef.current;
    const currentSymptom = symptom;
    setBusy(true);
    try {
      await ipc.applyRepair(id);
    } catch (e) {
      if (genRef.current === gen) {
        setMessage(errText(e));
        setBusy(false);
      }
      return;
    }
    if (genRef.current !== gen) return;
    setPreview(undefined);
    setShot(false);
    setMetrics(false);
    setSaved("");
    setMessage("Settings updated. Refreshing the report…");
    try {
      await ctx.refreshBootstrap();
      if (genRef.current !== gen) return;
      const refreshed = await ipc.previewReport(currentSymptom);
      if (genRef.current !== gen) return;
      setPreview(refreshed);
      setMessage("Settings updated. You can review the result before playing.");
    } catch (e) {
      if (genRef.current === gen) {
        setMessage(`Settings updated, but refreshing the report failed: ${errText(e)}`);
      }
    } finally {
      if (genRef.current === gen) setBusy(false);
    }
  };

  const save = async () => {
    if (!preview) return;
    const gen = genRef.current;
    setBusy(true);
    try {
      const path = await ipc.saveReport(preview.token, note, shot, metrics);
      if (genRef.current !== gen) return;
      setSaved(path);
      setMessage("");
    } catch (e) {
      if (genRef.current === gen) setMessage(errText(e));
    } finally {
      if (genRef.current === gen) setBusy(false);
    }
  };

  return (
    <dialog
      ref={dialog}
      aria-labelledby="incident-heading"
      onCancel={(e) => {
        e.preventDefault();
        dialog.current?.close();
      }}
      onClose={() => {
        genRef.current += 1;
        setOpen(false);
        select("");
        setPreview(undefined);
        setBusy(false);
        void ipc.clearReportReview().catch(() => {});
      }}
      className="m-auto rounded-xl p-5 backdrop:bg-black/60"
      style={{ width: 610, maxWidth: "94vw", maxHeight: "90vh", background: "var(--bg-high)", color: "var(--text-primary)" }}>
      <div className="flex flex-col gap-3 text-[13px]">
        <div className="flex items-center justify-between">
          <h2 id="incident-heading" className="text-lg font-bold">Fix or report a problem</h2>
          <button className="l-btn" onClick={() => dialog.current?.close()}>Close</button>
        </div>
        <div className="flex flex-wrap gap-2">
          {symptoms.map(s => <button key={s} disabled={busy} aria-pressed={symptom === s}
            className={symptom === s ? "l-btn l-btn-primary" : "l-btn"} onClick={() => select(s)}>{s}</button>)}
        </div>
        {symptom === symptoms[1] && <p>Next time you see the problem, press F12 to save a screenshot and performance details.</p>}
        {symptom && <label>What were you doing when this happened?
          <input className="block w-full border rounded p-2 mt-1 bg-transparent" maxLength={300}
            placeholder="Optional · leave out personal information" value={note} onChange={e => setNote(e.target.value)} />
        </label>}
        {busy && !message && <p role="status">Working…</p>}
        {preview && <>
          <p>{preview.check.status === "timed_out" ? "System check timed out" :
            preview.check.checks?.filter(c => c.severity !== "ok").map(c => c.title).join(" · ") || "System check passed"} · Cache scan deferred</p>
          <p className="whitespace-pre-wrap break-words">{preview.summary}</p>
          {preview.repairNotice && <p>Repair unavailable · {preview.repairNotice}</p>}
          {preview.repairs.map(q => (
            <div key={q.proposal_id} className="rounded border p-3 flex flex-col items-start gap-2 break-all">
              <strong>{q.key} · {q.old} → {q.new}</strong>
              <p>{q.evidence}</p>
              <details className="text-xs">
                <summary>{q.target}</summary>
                <p>{q.rule_id} · incident {q.incident_id} · proposal {q.proposal_id}</p>
                <p>SHA-256 {q.expected_file_sha256}</p>
              </details>
              <button className="l-btn" disabled={busy || ctx.disabled} onClick={() => void apply(q.proposal_id)}>
                {q.undo ? "Undo repair" : "Back up and apply fix"}
              </button>
            </div>
          ))}
          {preview.snapshot && <label className="flex items-center gap-2">
            <img width={120} src={preview.snapshot} alt="F12 preview" />
            <input type="checkbox" disabled={!!saved} checked={shot} onChange={e => setShot(e.target.checked)} />
            Include F12 screenshot and details (may show personal information)
          </label>}
          {preview.csvBytes > 0 && <label><input type="checkbox" disabled={!!saved} checked={metrics}
            onChange={e => setMetrics(e.target.checked)} /> Include PresentMon data</label>}
          <div className="rounded border p-3 text-xs break-words">
            <strong>ZIP contents · about {fmtBytes(preview.bytes + (shot ? preview.shotBytes : 0) + (metrics ? preview.csvBytes : 0))} before compression</strong>
            <p>{[...preview.files, ...(shot ? ["optional/snapshot.bmp", "optional/snapshot.txt"] : []),
              ...(metrics ? ["optional/presentmon.csv"] : [])].join(" · ")}</p>
          </div>
          <div className="flex gap-2">
            {!saved && <button disabled={busy} className="l-btn l-btn-primary" onClick={() => void save()}>Save Report ZIP</button>}
            <button className="l-btn" onClick={() => void navigator.clipboard.writeText(preview.summary)
              .then(() => setMessage("Summary copied.")).catch(e => setMessage(errText(e)))}>Copy Support Summary</button>
          </div>
        </>}
        <p>Saved locally on your PC with personal paths and sensitive keys redacted. Only allowlisted diagnostic files are included, and nothing is uploaded automatically.</p>
        {saved && <p className="break-all">Saved {saved}</p>}
        {message && <p role="status" className="break-all">{message}</p>}
      </div>
    </dialog>
  );
}

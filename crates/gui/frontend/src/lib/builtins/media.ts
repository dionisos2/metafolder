// `media:reencode` (doc "Re-encoding a video"): re-encodes the videos the GUI
// plays badly, each beside its original with a copy of its fields. The work is
// the Rust behind `media_reencode`, shared with `mf media reencode`; the shell
// picks the records, and runs it as a job (lib/jobs) that `job:stop` stops.

import { registerArgs } from "../commandArgs";
import { surfacePanel } from "../commands";
import { invoke, listen } from "../ipc";
import { jobs } from "../jobs";
import { status } from "../status";
import type { ExecContext } from "../types";
import { repoOf } from "./repository";
import type { Builtins } from "./types";

const CODECS = ["hevc", "h264", "vp9"];
const SIZES = ["keep", "2160p", "1080p", "720p", "480p"];

registerArgs("media:reencode", [
  {
    name: "codec",
    prompt: () => "Re-encode in which codec? (hevc / h264 / vp9)",
    complete: () => [...CODECS],
  },
  {
    name: "size",
    prompt: () => "At which height? (keep: the original's)",
    complete: () => [...SIZES],
  },
  {
    name: "which",
    optional: true,
    prompt: () => "Which videos? (slow: those played badly / all)",
    complete: () => ["slow", "all"],
  },
]);

type Outcome = { placed: number; ok: boolean; status: string; message: string };
type Progress = {
  job: number;
  index: number;
  count: number;
  path: string;
  seconds: number;
  total: number | null;
};

/** The records named: the checked ones, else the highlighted one — what the
 *  viewer shows. `null` after saying there is none. */
async function named(ws: string): Promise<string[] | null> {
  const checked = await invoke<unknown>("ws_get_var", { wsId: ws, key: "selected_metarecords" });
  const uuids = Array.isArray(checked) ? checked.filter((u) => typeof u === "string") : [];
  if (uuids.length > 0) return uuids;
  const shown = (await invoke<unknown>("ws_get_var", {
    wsId: ws,
    key: "selected_metarecord",
  })) as { uuid?: unknown } | null;
  if (shown && typeof shown.uuid === "string") return [shown.uuid];
  await status("nothing is checked nor highlighted: no video to re-encode", "info");
  return null;
}

const baseName = (path: string) => path.slice(path.lastIndexOf("/") + 1);

async function reencode(
  ws: string | null,
  slot: ExecContext["slot"],
  codec: string,
  size: string,
  which: string,
): Promise<void> {
  const repo = repoOf(ws);
  if (!ws || !repo) {
    await status("no active repository");
    return;
  }
  if (!CODECS.includes(codec)) {
    await status(`unknown codec: "${codec}" (expected ${CODECS.join(", ")})`);
    return;
  }
  if (which !== "" && which !== "slow" && which !== "all") {
    await status(`unknown choice: "${which}" (expected slow or all)`);
    return;
  }
  const uuids = await named(ws);
  if (uuids === null) return;
  let jobId = -1;
  const job = jobs.start(ws, "media:reencode", {
    stop: () => void invoke("media_reencode_stop", { job: jobId }),
  });
  jobId = job.id;
  const unlisten = await listen<Progress>("reencode-progress", (event) => {
    const p = event.payload;
    if (p.job !== job.id) return;
    job.update({
      phase: `${p.index + 1}/${p.count} ${baseName(p.path)}`,
      done: Math.floor(p.seconds),
      total: p.total === null ? null : Math.round(p.total),
    });
  });
  let outcome: Outcome;
  try {
    outcome = await invoke<Outcome>("media_reencode", {
      repo,
      query: { type: "uuid_in", uuids },
      named: true,
      all: which === "all",
      codecName: codec,
      size: size.trim() === "" ? "keep" : size.trim(),
      job: job.id,
    });
  } catch (e) {
    await status(e instanceof Error ? e.message : String(e));
    return;
  } finally {
    unlisten();
    job.end();
  }
  if (outcome.message) {
    await surfacePanel({ ws, slot }, "message");
    await invoke("append_message", { wsId: ws, text: outcome.message });
  }
  await status(outcome.status, outcome.ok ? "info" : "error");
}

export const mediaBuiltins: Builtins = {
  "media:reencode": async (args, context) => {
    await reencode(context.ws, context.slot, args[0] ?? "", args[1] ?? "", args[2] ?? "");
  },
};

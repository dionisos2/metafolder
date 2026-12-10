// The shell's own long commands, shown in the task bar (doc "Status bar and
// task bar").
//
// A builtin that loops over many quick calls — trashing a hundred duplicate
// copies one by one — is invisible to the other two indicators: no call lasts
// long enough to be announced (lib/working), and it is no daemon task. Yet the
// run as a whole can take minutes, and with nothing on screen it reads as a
// command that did nothing. Such a command registers a job for its whole run
// and reports its counts, the way a script does with `mf gui progress`.

import { WORKING_GRACE_MS } from "./working";

/** One running job, as the task bar draws it. `done`/`total` give a bar when
 *  both are known, `phase` names the current step. */
export interface Job {
  id: number;
  /** The workspace it runs for: shown while that workspace is on screen. */
  workspace: string;
  label: string;
  phase: string | null;
  done: number | null;
  total: number | null;
  /** When it started (ms since the epoch), for the grace before it shows. */
  started: number;
  /** Whether it can be stopped now: it was started with a stop, and has not
   *  been stopped yet. */
  stoppable: boolean;
}

export type JobProgress = Partial<Pick<Job, "phase" | "done" | "total">>;

/** How a job is stopped: what to call, once, when asked to (`job:stop`). The
 *  job goes on until its work notices and ends it. */
export interface JobOptions {
  stop?: () => void;
}

export interface JobHandle {
  id: number;
  /** Whether it was asked to stop: work between steps checks it. */
  readonly stopped: boolean;
  /** Changes what is named; ignored once the job has ended. */
  update(progress: JobProgress): void;
  /** Removes the entry; a second call does nothing. */
  end(): void;
}

export interface Jobs {
  start(workspace: string, label: string, options?: JobOptions): JobHandle;
  /** Runs `work` as one job, ended however `work` returns or throws. */
  run<T>(
    workspace: string,
    label: string,
    work: (job: JobHandle) => Promise<T>,
    options?: JobOptions,
  ): Promise<T>;
  /** Asks a stoppable job to stop; false when it is none, or already asked. */
  stop(id: number): boolean;
  list(): Job[];
  /** Calls `listener` with the list on every change; returns the unsubscribe. */
  subscribe(listener: (jobs: Job[]) => void): () => void;
}

export function createJobs(): Jobs {
  const running = new Map<number, Job>();
  const listeners = new Set<(jobs: Job[]) => void>();
  let nextId = 0;

  const list = () => [...running.values()].map((job) => ({ ...job }));
  const notify = () => {
    const now = list();
    for (const listener of listeners) listener(now);
  };

  const stops = new Map<number, () => void>();
  const stoppedIds = new Set<number>();

  function start(workspace: string, label: string, options: JobOptions = {}): JobHandle {
    const id = nextId++;
    running.set(id, {
      id,
      workspace,
      label,
      phase: null,
      done: null,
      total: null,
      started: Date.now(),
      stoppable: options.stop !== undefined,
    });
    if (options.stop) stops.set(id, options.stop);
    notify();
    return {
      id,
      get stopped() {
        return stoppedIds.has(id);
      },
      update(progress) {
        const job = running.get(id);
        if (!job) return;
        Object.assign(job, progress);
        // A stopping job says so whatever step it reports.
        if (stoppedIds.has(id)) job.phase = "stopping";
        notify();
      },
      end() {
        stops.delete(id);
        stoppedIds.delete(id);
        if (running.delete(id)) notify();
      },
    };
  }

  function stop(id: number): boolean {
    const job = running.get(id);
    const halt = stops.get(id);
    if (!job || !halt) return false;
    stops.delete(id);
    stoppedIds.add(id);
    job.stoppable = false;
    job.phase = "stopping";
    notify();
    halt();
    return true;
  }

  return {
    start,
    async run(workspace, label, work, options) {
      const job = start(workspace, label, options);
      try {
        return await work(job);
      } finally {
        job.end();
      }
    },
    stop,
    list,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
}

/** The shell's single registry, which the task bar shows. */
export const jobs = createJobs();

/** The jobs the task bar shows at `now`: those of the workspaces on screen that
 *  have run for the grace of a slow daemon call — a run over in a moment must
 *  not flash an entry (doc "Status bar and task bar"). Pure, so it is
 *  unit-tested. */
export function shownJobs(list: Job[], visible: string[], now: number): Job[] {
  return list.filter(
    (job) => visible.includes(job.workspace) && now - job.started >= WORKING_GRACE_MS,
  );
}

/** The job `job:stop` stops in `workspace`: the one named by `id`, or without
 *  one the newest that can be stopped; `null` when there is none. Pure. */
export function jobToStop(list: Job[], workspace: string, id: string | null): number | null {
  const candidates = list.filter((job) => job.workspace === workspace && job.stoppable);
  if (id !== null && id.trim() !== "") {
    const wanted = Number(id);
    return candidates.find((job) => job.id === wanted)?.id ?? null;
  }
  return candidates.reduce<Job | null>((newest, job) =>
    newest === null || job.started >= newest.started ? job : newest, null)?.id ?? null;
}

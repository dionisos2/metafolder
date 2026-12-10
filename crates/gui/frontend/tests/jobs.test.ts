// The shell's own long commands in the task bar (doc "Status bar and task bar"):
// a command that loops over many quick calls — none of them slow enough to be
// announced on its own — shows one entry for the whole run, with its counts.

import { describe, expect, test } from 'vitest';
import { createJobs, jobToStop, shownJobs } from '../src/lib/jobs';
import { WORKING_GRACE_MS } from '../src/lib/working';

describe('shell jobs', () => {
  test('a job is listed from its start to its end', () => {
    const jobs = createJobs();
    const job = jobs.start('ws-1', 'mf:duplicate keep');
    expect(jobs.list()).toEqual([
      {
        id: job.id,
        workspace: 'ws-1',
        label: 'mf:duplicate keep',
        phase: null,
        done: null,
        total: null,
        started: expect.any(Number),
        stoppable: false,
      },
    ]);
    job.end();
    expect(jobs.list()).toEqual([]);
  });

  test('progress updates the entry, keeping what it does not name', () => {
    const jobs = createJobs();
    const job = jobs.start('ws-1', 'x');
    job.update({ phase: 'trashing', total: 4 });
    job.update({ done: 1 });
    expect(jobs.list()[0]).toMatchObject({ phase: 'trashing', done: 1, total: 4 });
  });

  test('listeners hear every change; ending twice is harmless', () => {
    const jobs = createJobs();
    const seen: number[] = [];
    jobs.subscribe((list) => seen.push(list.length));
    const job = jobs.start('ws-1', 'x');
    job.update({ done: 1 });
    job.end();
    job.end();
    job.update({ done: 2 });
    expect(seen).toEqual([1, 1, 0]);
    expect(jobs.list()).toEqual([]);
  });

  test('shownJobs keeps those that have run for the grace, on screen', () => {
    const job = (id: number, workspace: string, started: number) => ({
      id, workspace, label: 'x', phase: null, done: null, total: null, started, stoppable: false,
    });
    const list = [job(0, 'ws-1', 1000), job(1, 'ws-1', 1200), job(2, 'ws-2', 1000)];
    expect(shownJobs(list, ['ws-1'], 1000 + WORKING_GRACE_MS).map((j) => j.id)).toEqual([0]);
    expect(shownJobs(list, ['ws-1', 'ws-2'], 1500).map((j) => j.id)).toEqual([0, 1, 2]);
    expect(shownJobs(list, ['ws-1'], 1000 + WORKING_GRACE_MS - 1)).toEqual([]);
  });

  test('run ends the job whether the work succeeds or throws', async () => {
    const jobs = createJobs();
    await jobs.run('ws-1', 'ok', async () => {
      expect(jobs.list()).toHaveLength(1);
    });
    await expect(
      jobs.run('ws-1', 'fails', async () => {
        throw new Error('boom');
      }),
    ).rejects.toThrow('boom');
    expect(jobs.list()).toEqual([]);
  });
});

describe('stopping a job', () => {
  test('a job started with a stop can be stopped, once', () => {
    const jobs = createJobs();
    let stops = 0;
    const job = jobs.start('ws-1', 'media:reencode', { stop: () => (stops += 1) });
    expect(jobs.list()[0]).toMatchObject({ stoppable: true });
    expect(jobs.stop(job.id)).toBe(true);
    expect(jobs.stop(job.id)).toBe(false);
    expect(stops).toBe(1);
    // It stays listed until its work has ended, saying so.
    expect(jobs.list()[0]).toMatchObject({ phase: 'stopping', stoppable: false });
    expect(job.stopped).toBe(true);
    job.end();
    expect(jobs.list()).toEqual([]);
  });

  test('a job without a stop cannot be stopped', () => {
    const jobs = createJobs();
    const job = jobs.start('ws-1', 'mf:duplicate keep');
    expect(jobs.stop(job.id)).toBe(false);
    expect(job.stopped).toBe(false);
    expect(jobs.stop(999)).toBe(false);
  });

  test('progress no longer hides that it is stopping', () => {
    const jobs = createJobs();
    const job = jobs.start('ws-1', 'x', { stop: () => {} });
    jobs.stop(job.id);
    job.update({ phase: 'film.webm', done: 2 });
    expect(jobs.list()[0]).toMatchObject({ phase: 'stopping', done: 2 });
  });

  test('run hands the stop to the job', async () => {
    const jobs = createJobs();
    let stops = 0;
    const done = jobs.run('ws-1', 'x', async (job) => {
      jobs.stop(job.id);
      return job.stopped;
    }, { stop: () => (stops += 1) });
    expect(await done).toBe(true);
    expect(stops).toBe(1);
  });

  test('without a name, the newest stoppable job of the workspace is stopped', () => {
    const job = (id: number, workspace: string, stoppable: boolean) => ({
      id, workspace, label: 'x', phase: null, done: null, total: null, started: id, stoppable,
    });
    const list = [job(0, 'ws-1', true), job(1, 'ws-1', true), job(2, 'ws-1', false), job(3, 'ws-2', true)];
    expect(jobToStop(list, 'ws-1', null)).toBe(1);
    expect(jobToStop(list, 'ws-1', '0')).toBe(0);
    expect(jobToStop(list, 'ws-1', '2')).toBe(null);
    expect(jobToStop(list, 'ws-3', null)).toBe(null);
  });
});

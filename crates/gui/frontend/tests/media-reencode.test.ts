// `media:reencode <codec> <size> [all]` (doc "Re-encoding a video"): the checked
// metarecords, else the one highlighted — what the viewer shows. The work is the
// shared Rust behind `media_reencode`; the shell runs it as a job that can be
// stopped, its progress coming as `reencode-progress` events.

import { beforeEach, describe, expect, test, vi } from 'vitest';
import { argSpecFor, dispatch } from '../src/lib/commands';
import type { CompletionFn } from '../src/lib/completions';
import { jobs } from '../src/lib/jobs';
import { store } from '../src/lib/store.svelte';

const { invoked, state, listeners } = vi.hoisted(() => {
  const state: {
    vars: Record<string, unknown>;
    run: ((args: any) => Promise<unknown>) | null;
  } = { vars: {}, run: null };
  return {
    invoked: [] as { cmd: string; args: any }[],
    state,
    listeners: new Map<string, (event: { payload: any }) => void>(),
  };
});

vi.mock('../src/lib/ipc', () => ({
  invoke: vi.fn(async (cmd: string, args: any) => {
    invoked.push({ cmd, args });
    if (cmd === 'ws_get_var') return state.vars[args.key] ?? null;
    if (cmd === 'media_reencode' && state.run) return state.run(args);
    if (cmd === 'media_reencode')
      return { placed: 1, ok: true, status: '1 of 1 video(s) re-encoded in hevc', message: 'made' };
    if (cmd === 'media_reencode_stop') return true;
    return null;
  }),
  listen: vi.fn(async (name: string, handler: (event: { payload: any }) => void) => {
    listeners.set(name, handler);
    return () => listeners.delete(name);
  }),
}));

const runs = () => invoked.filter((i) => i.cmd === 'media_reencode').map((i) => i.args);
const messages = () =>
  invoked.filter((i) => i.cmd === 'append_message').map((i) => i.args.text as string);

beforeEach(() => {
  invoked.length = 0;
  state.vars = {};
  state.run = null;
  store.workspaces = [{ id: 'ws-1', name: 'one', active_repo: 'r1', repo_name: null }];
  store.layout.left = { ...store.layout.left, workspace_id: 'ws-1' };
  store.layout.focused = 'left';
});

describe('media:reencode', () => {
  test('asks the codec, then the size, each with its choices', async () => {
    const spec = argSpecFor('media:reencode')!;
    expect(spec.map((a) => a.name)).toEqual(['codec', 'size', 'which']);
    expect(await (spec[0].complete as CompletionFn)('', [])).toEqual(['hevc', 'h264', 'vp9']);
    expect(await (spec[1].complete as CompletionFn)('', ['hevc'])).toEqual([
      'keep',
      '2160p',
      '1080p',
      '720p',
      '480p',
    ]);
    expect(spec[2].optional).toBe(true);
    expect(spec[0].initial).toBeUndefined();
  });

  test('re-encodes the checked metarecords, the slow ones only by default', async () => {
    state.vars = {
      selected_metarecords: ['u1', 'u2'],
      selected_metarecord: { uuid: 'u3', repo: 'r1' },
    };
    expect(await dispatch('media:reencode hevc 1080p')).toEqual({ ok: true });
    expect(runs()).toEqual([
      {
        repo: 'r1',
        query: { type: 'uuid_in', uuids: ['u1', 'u2'] },
        named: true,
        all: false,
        codecName: 'hevc',
        size: '1080p',
        job: expect.any(Number),
      },
    ]);
    expect(messages()).toContain('made');
  });

  test('without a check, the highlighted one; with all, whether slow or not', async () => {
    state.vars = { selected_metarecord: { uuid: 'u3', repo: 'r1' } };
    await dispatch('media:reencode h264 keep all');
    expect(runs()[0]).toMatchObject({
      query: { type: 'uuid_in', uuids: ['u3'] },
      all: true,
      codecName: 'h264',
      size: 'keep',
    });
  });

  test('nothing checked nor highlighted: nothing runs', async () => {
    await dispatch('media:reencode hevc keep');
    expect(runs()).toEqual([]);
  });

  test('an unknown codec is refused before anything runs', async () => {
    state.vars = { selected_metarecord: { uuid: 'u3', repo: 'r1' } };
    await dispatch('media:reencode av1 keep');
    expect(runs()).toEqual([]);
  });

  test('the run is a job: its progress shows, and stopping it stops the Rust run', async () => {
    state.vars = { selected_metarecord: { uuid: 'u3', repo: 'r1' } };
    let finish: (value: unknown) => void = () => {};
    state.run = () => new Promise((resolve) => (finish = resolve));
    const done = dispatch('media:reencode hevc keep');
    await vi.waitFor(() => expect(runs()).toHaveLength(1));
    const job = runs()[0].job as number;
    listeners.get('reencode-progress')!({
      payload: { job, index: 1, count: 3, path: '/films/film.webm', seconds: 12.4, total: 60 },
    });
    // Another run's progress is not this one's.
    listeners.get('reencode-progress')!({
      payload: { job: job + 1000, index: 0, count: 1, path: '/x', seconds: 1, total: 2 },
    });
    expect(jobs.list()).toEqual([
      expect.objectContaining({
        id: job,
        label: 'media:reencode',
        phase: '2/3 film.webm',
        done: 12,
        total: 60,
        stoppable: true,
      }),
    ]);
    await dispatch(`job:stop ${job}`);
    expect(invoked).toContainEqual({ cmd: 'media_reencode_stop', args: { job } });
    finish({ placed: 1, ok: false, status: 'stopped', message: 'stopped: 2 left' });
    await done;
    expect(jobs.list()).toEqual([]);
    expect(listeners.has('reencode-progress')).toBe(false);
  });
});

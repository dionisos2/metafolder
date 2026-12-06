// `mf:move <selection|query> <repository> <path>` (doc "Moving records to
// another repository"): the GUI half of `mf move`. The shell works out the
// query and the target; the move itself is the shared Rust behind `move_run`.

import { beforeEach, describe, expect, test, vi } from 'vitest';
import { argSpecFor, dispatch } from '../src/lib/commands';
import type { CompletionFn } from '../src/lib/completions';
import { store } from '../src/lib/store.svelte';

const { invoked, state } = vi.hoisted(() => {
  const state: {
    vars: Record<string, unknown>;
    outcome: { moved: number; ok: boolean; status: string; message: string };
  } = {
    vars: {},
    outcome: { moved: 1, ok: true, status: '1 item(s), 1 record(s) moved to archive', message: 'm' },
  };
  return { invoked: [] as { cmd: string; args: any }[], state };
});

vi.mock('../src/lib/ipc', () => ({
  invoke: vi.fn(async (cmd: string, args: any) => {
    invoked.push({ cmd, args });
    if (cmd === 'ws_get_var') return state.vars[args.key] ?? null;
    if (cmd === 'move_run') return state.outcome;
    if (cmd !== 'daemon_request') return null;
    if (args.method === 'GET' && args.path === '/repos')
      return {
        status: 200,
        body: [
          { repo_uuid: 'r1', name: 'photos', root: '/p' },
          { repo_uuid: 'r2', name: 'archive', root: '/a' },
        ],
      };
    return { status: 200, body: {} };
  }),
  listen: vi.fn(async () => () => {}),
}));

const LIST_QUERY = { type: 'is_present', field: 'kept' };
const moves = () => invoked.filter((i) => i.cmd === 'move_run').map((i) => i.args);
const messages = () =>
  invoked.filter((i) => i.cmd === 'append_message').map((i) => i.args.text as string);

beforeEach(() => {
  invoked.length = 0;
  state.vars = { 'metarecord-list:effective-query': LIST_QUERY };
  state.outcome = {
    moved: 1,
    ok: true,
    status: '1 item(s), 1 record(s) moved to archive',
    message: 'moved to archive: /a.jpg',
  };
  store.workspaces = [{ id: 'ws-1', name: 'one', active_repo: 'r1', repo_name: null }];
  store.layout.left = { ...store.layout.left, workspace_id: 'ws-1' };
  store.layout.focused = 'left';
});

describe('mf:move', () => {
  test('asks what, then which other repository, then where', async () => {
    const spec = argSpecFor('mf:move')!;
    expect(spec.map((a) => a.name)).toEqual(['source', 'repository', 'path']);
    expect(await (spec[0].complete as CompletionFn)('', [])).toEqual(['selection', 'query']);
    // Every loaded repository but the workspace's own.
    expect(await (spec[1].complete as CompletionFn)('', ['selection'])).toEqual(['archive']);
    // Nothing filled in: an empty answer keeps the relative paths.
    expect(spec[2].initial).toBeUndefined();
  });

  test('moves the list query to the named repository, keeping the paths', async () => {
    expect(await dispatch('mf:move query archive ""')).toEqual({ ok: true });
    expect(moves()).toEqual([
      { repo: 'r1', target: 'r2', targetName: 'archive', query: LIST_QUERY, path: null },
    ]);
    expect(messages()).toContain('moved to archive: /a.jpg');
    expect(invoked).toContainEqual(
      expect.objectContaining({
        cmd: 'ws_set_var',
        args: expect.objectContaining({ key: 'metarecords:dirty' }),
      }),
    );
  });

  test('moves the checked metarecords under a directory', async () => {
    state.vars.selected_metarecords = ['c1', 'c2'];
    await dispatch('mf:move selection archive /inbox');
    expect(moves()[0].query).toEqual({ type: 'uuid_in', uuids: ['c1', 'c2'] });
    expect(moves()[0].path).toBe('/inbox');
  });

  test('an empty selection moves nothing', async () => {
    await dispatch('mf:move selection archive ""');
    expect(moves()).toEqual([]);
  });

  test('a refusal goes to the message log, and nothing is marked dirty', async () => {
    state.outcome = { moved: 0, ok: false, status: 'refused', message: 'The move is refused' };
    await dispatch('mf:move query archive ""');
    expect(messages()).toContain('The move is refused');
    expect(invoked.some((i) => i.cmd === 'ws_set_var' && i.args.key === 'metarecords:dirty')).toBe(
      false,
    );
  });

  test('an unknown repository is said, not moved to', async () => {
    await dispatch('mf:move query nowhere ""');
    expect(moves()).toEqual([]);
  });
});

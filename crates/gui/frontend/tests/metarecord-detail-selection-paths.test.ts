// metarecord-detail's file actions target the DISPLAYED record's own file.
//
// The panel used to mirror `selected_paths` into `currentPaths` and hand that
// to the right-click "File" menu (rename / duplicate / move to trash), while
// the "Metarecord" half of the same menu used the loaded record. The two are
// independent variables, and a panel is allowed to move `selected_metarecord`
// ALONE — following a reference here, a duplicates row — so
// after such a move the File menu still named the *previously* selected file:
// the menu said one record and renamed another. The paths are now resolved
// from the loaded record's own `mfr_path`, so there is nothing left to diverge.

import { describe, expect, test, vi, beforeEach } from 'vitest';
import { globalStub } from './support/global';
import { panelHistoryOf } from '/__history.js';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { shippedDefaults, shippedSettings } from './support/shipped-defaults';

const PANEL_DIR = resolve(process.cwd(), '../default-config/panel-types/metarecord-detail');

const REPO = 'repo-1';
/** Every record is a file at /tmp/repo/<uuid>.txt. */
const pathOf = (uuid: string) => `/tmp/repo/${uuid}.txt`;

// Intercept the shared file-menu builder to read back the path it is given.
const spy = vi.hoisted(() => ({ calls: [] as { path: string }[] }));
vi.mock('/__file-actions.js', async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  const original = actual.fileMenuItems as (o: { path: string }) => unknown[];
  return {
    ...actual,
    fileMenuItems: (options: { path: string }) => {
      spy.calls.push(options);
      return original(options);
    },
  };
});

function shadowFor(): ShadowRoot {
  const html = readFileSync(resolve(PANEL_DIR, 'index.html'), 'utf8');
  const doc = new DOMParser().parseFromString(html, 'text/html');
  const host = document.createElement('div');
  document.body.append(host);
  const shadow = host.attachShadow({ mode: 'open' });
  const body = document.createElement('div');
  body.className = 'mf-panel-body';
  for (const child of [...doc.body.childNodes]) {
    if (child.nodeName === 'SCRIPT' || child.nodeName === 'STYLE') continue;
    body.append(child);
  }
  shadow.append(body);
  return shadow;
}

async function mountPanel(firstUuid: string) {
  const noop = () => {};
  const store = new Map<string, unknown>([
    ['selected_metarecord', { uuid: firstUuid, repo: REPO }],
    ['selected_paths', [pathOf(firstUuid)]],
  ]);
  const subscriptions = new Map<string, (value: unknown) => void>();
  const menuBuilders: (() => unknown[])[] = [];
  const invoke = vi.fn(() => null);
  const api = {
    ready: Promise.resolve(),
    workspaceId: 'ws-1',
    panelType: 'metarecord-detail',
    guiServer: 'http://127.0.0.1:7524',
    sessionToken: 'token',
    pageSize: 100,
    settings: shippedSettings(),
    defaults: shippedDefaults(),
    visible: true,
    onVisibility: noop,
    whenVisible: (fn: () => unknown) => void fn(),
    bench: { measure: (_n: string, fn: () => unknown) => fn(), record: noop },
    daemon: {
      query: async () => ({ uuids: [], nextCursor: null, total: 0 }),
      treePaths: async (_repo: string, _field: string, uuids: string[]) =>
        Object.fromEntries(uuids.map((uuid) => [uuid, [] as string[]])),
      metarecords: async () => new Map(),
      fields: async () => [],
      request: async () => ({ status: 200, body: null }),
      call: async (method: string, path: string) => {
        const match = /\/metarecords\/([^/?]+)$/.exec(path);
        if (method === 'GET' && match) return { uuid: match[1], version: 1, fields: [] };
        return null;
      },
      resolvePath: async () => '',
      resolveTreeRef: async () => '',
      repoRoot: async () => '/tmp/repo',
      repoInternalDir: async () => '/tmp/repo/.metafolder/internal',
      metarecordPaths: async (_repo: string, metarecord: { uuid: string }) => [
        pathOf(metarecord.uuid),
      ],
    },
    changes: { sync: async () => {}, subscribe: () => () => {} },
    query: { parse: async () => null, expand: async () => '', grammarSource: async () => '' },
    pick: { start: async () => '' },
    config: {
      refSeed: async () => null,
      labelSeparator: async () => ' | ',
    },
    recent: { touch: async () => {}, list: async () => [] },
    global: globalStub(),
    workspace: {
      get: async (key: string) => store.get(key) ?? null,
      set: async (key: string, value: unknown) => void store.set(key, value),
      adoptRepo: async () => {},
      onChange: (key: string, cb: (value: unknown) => void) => subscriptions.set(key, cb),
    },
    provide: vi.fn(),
    commands: { register: async () => {}, invoke },
    addKeybinding: async () => null,
    fs: {
      readDir: async () => [],
      stat: async () => ({}),
      exists: async () => true,
      homeDir: async () => '/home/user',
    },
    trash: {
      list: async () => [],
      restore: async () => '',
      remove: async () => {},
      empty: async () => 0,
    },
    history: { read: async () => [], append: async () => {} },
    statusBar: { message: async () => {}, error: async () => {} },
    messages: { list: async () => [], append: async () => {}, onAppend: noop },
    contextMenu: Object.assign(noop, {
      addDefaultItems: (build: () => unknown[]) => void menuBuilders.push(build),
    }),
  };
  const mod = await import('../../default-config/panel-types/metarecord-detail/main.js');
  const root = shadowFor();
  await mod.mount(root, api as never);
  await new Promise((r) => setTimeout(r, 0));
  return { subscriptions, menuBuilders, root, invoke, store };
}

/** The path the right-click File menu would act on, or null when it offers none. */
function menuPath(menuBuilders: (() => unknown[])[]): string | null {
  spy.calls.length = 0;
  for (const build of menuBuilders) build();
  return spy.calls.at(-1)?.path ?? null;
}

describe('metarecord-detail file actions', () => {
  beforeEach(() => {
    spy.calls.length = 0;
  });

  test('target the displayed record, not the last published selected_paths', async () => {
    const { subscriptions, menuBuilders } = await mountPanel('aaa');
    expect(menuPath(menuBuilders)).toBe('/tmp/repo/aaa.txt');

    // A reference click: `selected_metarecord` moves ALONE — `selected_paths`
    // still names the record we came from.
    subscriptions.get('selected_metarecord')?.({ uuid: 'bbb', repo: REPO });
    await new Promise((r) => setTimeout(r, 0));

    expect(menuPath(menuBuilders)).toBe('/tmp/repo/bbb.txt');
  });
});

describe('metarecord-detail ↗ button', () => {
  const button = (root: ShadowRoot) =>
    root.querySelector<HTMLButtonElement>('#metarecord-head .mf-open-show')!;

  test('publishes the displayed file, then opens the viewer beside', async () => {
    const { subscriptions, root, invoke, store } = await mountPanel('aaa');
    // A reference click moved `selected_metarecord` alone: the paths are stale.
    subscriptions.get('selected_metarecord')?.({ uuid: 'bbb', repo: REPO });
    await new Promise((r) => setTimeout(r, 0));
    button(root).click();
    await new Promise((r) => setTimeout(r, 0));
    expect(store.get('selected_paths')).toEqual([pathOf('bbb')]);
    expect(invoke).toHaveBeenCalledWith(['panel:open', 'other', 'viewer']);
  });
});

// Back and forward through the records shown are the panel's history, for the
// shell's `history:prev self` / `history:next self` (doc "metarecord-detail
// panel"): each moves the workspace's selection.
describe('metarecord-detail history', () => {
  test('back and forward move the selection through the records shown', async () => {
    const { subscriptions, root, store } = await mountPanel('aaa');
    const select = async (uuid: string) => {
      store.set('selected_metarecord', { uuid, repo: REPO });
      subscriptions.get('selected_metarecord')?.({ uuid, repo: REPO });
      await new Promise((r) => setTimeout(r, 0));
    };
    await select('aaa');
    await select('bbb');
    const history = panelHistoryOf(root);
    expect(history).not.toBeNull();

    await history!.prev();
    expect(store.get('selected_metarecord')).toEqual({ uuid: 'aaa', repo: REPO });
    await select('aaa'); // the move comes back through the listener
    await history!.next();
    expect(store.get('selected_metarecord')).toEqual({ uuid: 'bbb', repo: REPO });
  });

  test('last moves the selection to the newest record shown', async () => {
    const { subscriptions, root, store } = await mountPanel('aaa');
    const select = async (uuid: string) => {
      store.set('selected_metarecord', { uuid, repo: REPO });
      subscriptions.get('selected_metarecord')?.({ uuid, repo: REPO });
      await new Promise((r) => setTimeout(r, 0));
    };
    await select('aaa');
    await select('bbb');
    await select('ccc');
    const history = panelHistoryOf(root)!;
    await history.prev();
    await select('bbb');
    await history.prev();
    await select('aaa');
    await history.last();
    expect(store.get('selected_metarecord')).toEqual({ uuid: 'ccc', repo: REPO });
  });
});

describe('metarecord-detail ← → buttons', () => {
  const nav = (root: ShadowRoot, name: string) =>
    root.querySelector(`button[data-nav="${name}"]`) as HTMLButtonElement;

  test('walk the history, greyed out at its ends', async () => {
    const { subscriptions, root, store } = await mountPanel('aaa');
    const select = async (uuid: string) => {
      store.set('selected_metarecord', { uuid, repo: REPO });
      subscriptions.get('selected_metarecord')?.({ uuid, repo: REPO });
      await new Promise((r) => setTimeout(r, 0));
    };
    await select('aaa');
    expect(nav(root, 'back').disabled).toBe(true);
    expect(nav(root, 'forward').disabled).toBe(true);
    await select('bbb');
    expect(nav(root, 'back').disabled).toBe(false);

    nav(root, 'back').click();
    await new Promise((r) => setTimeout(r, 0));
    expect(store.get('selected_metarecord')).toEqual({ uuid: 'aaa', repo: REPO });
    await select('aaa'); // the move comes back through the listener
    expect(nav(root, 'back').disabled).toBe(true);
    expect(nav(root, 'forward').disabled).toBe(false);

    nav(root, 'forward').click();
    await new Promise((r) => setTimeout(r, 0));
    expect(store.get('selected_metarecord')).toEqual({ uuid: 'bbb', repo: REPO });
    await select('bbb');
    expect(nav(root, 'forward').disabled).toBe(true);
  });

  test('back is offered once the selection is cleared', async () => {
    const { subscriptions, root, store } = await mountPanel('aaa');
    await new Promise((r) => setTimeout(r, 0));
    store.set('selected_metarecord', null);
    subscriptions.get('selected_metarecord')?.(null);
    await new Promise((r) => setTimeout(r, 0));
    expect(nav(root, 'back').disabled).toBe(false);
  });
});

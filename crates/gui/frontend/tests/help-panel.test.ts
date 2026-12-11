// The help panel's keys (doc "help panel"): its search box is a text zone
// driven like the list's — `help:apply search [stay]`,
// `help:focus search [clear]` —, `cursor:parent` goes up to the page's topic,
// and the panel's history (`history:prev self`, `history:next self`) is the
// pages shown.

import { beforeEach, describe, expect, test, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { withRuns } from './support/runs';
import { historyOf, panelHistoryOf } from '/__history.js';

const PANEL_DIR = resolve(process.cwd(), '../default-config/panel-types/help');

const MANIFEST = [
  { id: 'documentation', title: 'Documentation', file: 'documentation.html' },
  { id: 'gui', title: 'GUI', file: 'gui.html', tags: ['Documentation'] },
  { id: 'help-panel', title: 'help panel', file: 'help-panel.html', tags: ['GUI'] },
];

function shadow(): ShadowRoot {
  const html = readFileSync(resolve(PANEL_DIR, 'index.html'), 'utf8');
  const doc = new DOMParser().parseFromString(html, 'text/html');
  const host = document.createElement('div');
  document.body.append(host);
  const root = host.attachShadow({ mode: 'open' });
  const body = document.createElement('div');
  body.className = 'mf-panel-body';
  for (const child of [...doc.body.childNodes]) {
    if (child.nodeName === 'SCRIPT' || child.nodeName === 'STYLE') continue;
    body.append(child);
  }
  root.append(body);
  return root;
}

type Handler = (...args: string[]) => unknown;

async function mountHelp(request: unknown = null) {
  const root = shadow();
  const handlers = new Map<string, Handler>();
  const provided: Record<string, () => unknown> = {};
  const setVar = vi.fn(async () => {});
  const append = vi.fn(async (_repo: string, _zone: string, _entry: string) => true);
  const api = {
    guiServer: 'http://gui',
    whenVisible: (fn: () => void) => fn(),
    provide: (fns: Record<string, () => unknown>) => Object.assign(provided, fns),
    commands: {
      keybindings: async () => [],
      register: async (name: string, spec: { handler: Handler }) => {
        handlers.set(name, spec.handler);
      },
      invoke: () => null,
    },
    query: { grammarSource: async () => '' },
    statusBar: { message: async () => {} },
    history: { read: async () => [], append, appendField: async () => true },
    workspace: { get: async () => request, set: setVar, onChange: () => {} },
  };
  const mod = await import('../../default-config/panel-types/help/main.js');
  await mod.mount(root, withRuns(api) as unknown as Metafolder.Api);
  const input = root.getElementById('help-search') as HTMLInputElement;
  const content = root.getElementById('help-content') as HTMLElement;
  const run = (name: string, ...args: string[]) => {
    // What the shell's `history:prev self` / `history:next self` run.
    if (name === 'history:prev self') return panelHistoryOf(root)!.prev();
    if (name === 'history:next self') return panelHistoryOf(root)!.next();
    if (name === 'history:last self') return panelHistoryOf(root)!.last();
    const handler = handlers.get(name);
    if (!handler) throw new Error(`${name} is not registered`);
    return handler(...args);
  };
  /** Show a page as typing its name and Enter would. */
  const show = (name: string) => {
    input.value = name;
    return run('help:apply', 'search');
  };
  // jsdom does not scroll: give the scroll box a scrollTop that holds a value.
  const scroll = root.getElementById('help-scroll') as HTMLElement;
  let top = 0;
  Object.defineProperty(scroll, 'scrollTop', {
    get: () => top,
    set: (v: number) => {
      top = v;
    },
  });
  return { root, input, content, run, provided, show, scroll, setVar, append };
}

beforeEach(() => {
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string) => {
      if (url.endsWith('/index.json')) return new Response(JSON.stringify(MANIFEST));
      const id = url.split('/').pop()?.replace('.html', '');
      return new Response(`<p>page ${id}</p>`);
    }),
  );
});

describe('images', () => {
  test('an image of a page is read from the documentation, not from the panel', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) => {
        if (url.endsWith('/index.json')) return new Response(JSON.stringify(MANIFEST));
        return new Response('<p><img src="images/shot.png"><img src="https://example.org/a.png"></p>');
      }),
    );
    const { content, show } = await mountHelp();
    await show('gui');
    const [own, external] = [...content.querySelectorAll('img')];
    expect(own.getAttribute('src')).toBe('http://gui/docs/images/shot.png');
    expect(external.getAttribute('src')).toBe('https://example.org/a.png');
  });
});

describe('the search box history', () => {
  test('help:apply records the text', async () => {
    const { input, run, append } = await mountHelp('repo-uuid');
    input.value = 'trash';
    await run('help:apply', 'search');
    await vi.waitFor(() =>
      expect(append).toHaveBeenCalledWith('repo-uuid', 'help:search', 'trash'),
    );
    expect(historyOf(input)).not.toBeNull();
  });
});

describe('the search box is a text zone', () => {
  test('help:open asks for the focus once: the request is then marked as served', async () => {
    const request = { topic: '', nonce: 1, focus: true };
    const { root, input, setVar } = await mountHelp(request);
    await new Promise((r) => setTimeout(r, 0));
    expect(root.activeElement).toBe(input);
    expect(setVar).toHaveBeenCalledWith('help.request', { ...request, focus: false });
  });

  test('opening the panel, or asking it for a page, leaves the box unfocused', async () => {
    const { root } = await mountHelp();
    await new Promise((r) => setTimeout(r, 0));
    expect(root.activeElement).toBeNull();
  });

  test('the box is tagged as the "search" focus scope', async () => {
    const { input } = await mountHelp();
    expect(input.dataset.mfFocus).toBe('search');
  });

  test('apply search runs the search and leaves the box; stay keeps the focus', async () => {
    const { root, input, content, run } = await mountHelp();
    input.focus();
    input.value = 'gui';
    await run('help:apply', 'search');
    expect(content.textContent).toBe('page gui');
    expect(root.activeElement).toBeNull();

    input.focus();
    input.value = 'help panel';
    await run('help:apply', 'search', 'stay');
    expect(content.textContent).toBe('page help-panel');
    expect(root.activeElement).toBe(input);
  });

  test('focus search gives the box the focus and keeps its text', async () => {
    const { root, input, run } = await mountHelp();
    input.value = 'gui';
    await run('help:focus', 'search');
    expect(root.activeElement).toBe(input);
    expect(input.value).toBe('gui');
  });

  test('focus search clear empties the box and gives it the focus', async () => {
    const { root, input, run } = await mountHelp();
    input.value = 'gui';
    await run('help:focus', 'search', 'clear');
    expect(input.value).toBe('');
    expect(root.activeElement).toBe(input);
  });
});

describe('cursor:parent', () => {
  test("goes up to the page of the current page's first tag", async () => {
    const { input, content, run, provided } = await mountHelp();
    input.value = 'help panel';
    await run('help:apply', 'search');
    await provided.parent();
    expect(content.textContent).toBe('page gui');
    expect(input.value).toBe('gui');
    await provided.parent();
    expect(content.textContent).toBe('page documentation');
  });

  test('does nothing on the entry page', async () => {
    const { input, content, run, provided } = await mountHelp();
    input.value = 'documentation';
    await run('help:apply', 'search');
    await provided.parent();
    expect(content.textContent).toBe('page documentation');
  });
});

describe('history', () => {
  test('back and forward walk the pages shown, like a browser', async () => {
    const { input, content, run, show } = await mountHelp();
    await show('documentation');
    await show('gui');
    await show('help panel');
    await run('history:prev self');
    expect(content.textContent).toBe('page gui');
    expect(input.value).toBe('gui');
    await run('history:prev self');
    expect(content.textContent).toBe('page documentation');
    await run('history:prev self');
    expect(content.textContent).toBe('page documentation');
    await run('history:next self');
    expect(content.textContent).toBe('page gui');
    await run('history:next self');
    expect(content.textContent).toBe('page help-panel');
    await run('history:next self');
    expect(content.textContent).toBe('page help-panel');
  });

  test('last goes forward to the newest page in one step', async () => {
    const { input, content, run, show } = await mountHelp();
    await show('documentation');
    await show('gui');
    await show('help panel');
    await run('history:prev self');
    await run('history:prev self');
    expect(content.textContent).toBe('page documentation');
    await run('history:last self');
    expect(content.textContent).toBe('page help-panel');
    expect(input.value).toBe('help-panel');
  });

  test('opening a page after going back drops the pages ahead', async () => {
    const { content, run, show } = await mountHelp();
    await show('documentation');
    await show('gui');
    await run('history:prev self');
    await show('help panel');
    await run('history:next self');
    expect(content.textContent).toBe('page help-panel');
    await run('history:prev self');
    expect(content.textContent).toBe('page documentation');
  });

  test('back from a search goes to the page shown before it', async () => {
    const { content, run, show, input } = await mountHelp();
    await show('gui');
    await show('#page');
    expect(content.hidden).toBe(true);
    await run('history:prev self');
    expect(content.hidden).toBe(false);
    expect(content.textContent).toBe('page gui');
    expect(input.value).toBe('gui');
  });

  test('a page shown twice in a row is one step', async () => {
    const { content, run, show } = await mountHelp();
    await show('documentation');
    await show('gui');
    await show('gui');
    await run('history:prev self');
    expect(content.textContent).toBe('page documentation');
  });
});

describe('scroll position', () => {
  test('a new page opens at its top', async () => {
    const { show, scroll } = await mountHelp();
    await show('documentation');
    scroll.scrollTop = 500;
    await show('gui');
    expect(scroll.scrollTop).toBe(0);
  });

  test('back and forward return to where each page was left', async () => {
    const { run, show, scroll } = await mountHelp();
    await show('documentation');
    scroll.scrollTop = 300;
    await show('gui');
    scroll.scrollTop = 700;
    await run('history:prev self');
    expect(scroll.scrollTop).toBe(300);
    await run('history:next self');
    expect(scroll.scrollTop).toBe(700);
  });

  test('a search lists its results from the top', async () => {
    const { show, scroll } = await mountHelp();
    await show('documentation');
    scroll.scrollTop = 300;
    await show('#page');
    expect(scroll.scrollTop).toBe(0);
  });
});

describe('the navigation buttons', () => {
  const nav = (root: ShadowRoot, name: string) =>
    root.querySelector(`button[data-nav="${name}"]`) as HTMLButtonElement;

  test('back, forward and up are greyed out with nowhere to go', async () => {
    const { root, show } = await mountHelp();
    await show('documentation');
    expect(nav(root, 'back').disabled).toBe(true);
    expect(nav(root, 'forward').disabled).toBe(true);
    expect(nav(root, 'up').disabled).toBe(true);
  });

  test('back and forward walk the history, and grey out at its ends', async () => {
    const { root, content, show } = await mountHelp();
    await show('documentation');
    await show('gui');
    expect(nav(root, 'back').disabled).toBe(false);
    nav(root, 'back').click();
    expect(content.textContent).toBe('page documentation');
    expect(nav(root, 'back').disabled).toBe(true);
    expect(nav(root, 'forward').disabled).toBe(false);
    nav(root, 'forward').click();
    expect(content.textContent).toBe('page gui');
    expect(nav(root, 'forward').disabled).toBe(true);
  });

  test('up goes to the topic the page belongs to', async () => {
    const { root, content, show } = await mountHelp();
    await show('help panel');
    expect(nav(root, 'up').disabled).toBe(false);
    nav(root, 'up').click();
    expect(content.textContent).toBe('page gui');
  });

  test('back is offered from a search, up is not', async () => {
    const { root, show } = await mountHelp();
    await show('gui');
    await show('#page');
    expect(nav(root, 'back').disabled).toBe(false);
    expect(nav(root, 'up').disabled).toBe(true);
  });
});

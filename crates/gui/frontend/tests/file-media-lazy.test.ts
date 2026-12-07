// The `viewer` panel never builds a media pipeline on sight
// (doc "Why a media file is not played on sight"): opening a video or an audio
// file shows its poster
// frame — rendered out of process by ffmpeg and cached — and the <video>/<audio>
// element is created only when playback is actually asked for.
//
// The bug that motivates it: mounting the element makes WebKit's web process
// build a GStreamer pipeline, and one that stalls (a software decoder on a
// GPU-less machine, a 4K AV1 stream) takes the whole UI down with it — no
// repaint, no keys, the window has to be killed. A tagging walk, which shows one
// file per question, hit it reliably.

import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';
import { STALL_MS } from '../../default-config/panel-types/viewer/catch-up.js';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { shippedDefaults, shippedSettings } from './support/shipped-defaults';

const PANEL_DIR = resolve(process.cwd(), '../default-config/panel-types/viewer');

/** The shell's mount path: the panel's body markup into a Shadow root. */
function shadowRoot(): ShadowRoot {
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

type Handler = (...args: string[]) => unknown;

const KINDS: Record<string, string> = {
  pdf: 'document',
  png: 'image',
  gif: 'gif',
  mp4: 'video',
  mp3: 'audio',
};

/** A stub API showing `path`, with no repository (so nothing else is fetched). */
function stub(path: string) {
  const noop = () => {};
  const handlers = new Map<string, Handler>();
  const vars = new Map<string, unknown>([
    ['selected_paths', [path]],
    ['selected_metarecord', null],
    ['active_repo', null],
  ]);
  return {
    handlers,
    api: {
      guiServer: 'http://127.0.0.1:7524',
      sessionToken: 'test-token',
      pageSize: 10,
      settings: shippedSettings(),
      defaults: shippedDefaults(),
      whenVisible: (fn: () => void) => fn(),
      provide: () => {},
      workspace: {
        get: async (key: string) => vars.get(key) ?? null,
        set: vi.fn(async () => {}),
        onChange: noop,
      },
      commands: {
        register: (name: string, opts: { handler?: Handler }) => {
          if (opts.handler) handlers.set(name, opts.handler);
          return Promise.resolve(null);
        },
        invoke: () => null,
      },
      daemon: { call: async () => ({}), repoRoot: async () => '/' },
      fs: {
        // What the GUI's content detection answers for these fixtures.
        stat: async (p: string) => ({ is_dir: false, kind: KINDS[p.split('.').pop() ?? ''] ?? null }),
        exists: async () => true,
        readDir: async () => [],
      },
      statusBar: { message: vi.fn(async () => {}), error: vi.fn(async () => {}) },
      recent: { touch: vi.fn(async () => {}) },
      contextMenu: Object.assign(noop, { addDefaultItems: noop }),
    },
  };
}

/** Let the panel's async render settle. */
const flush = async () => {
  for (let i = 0; i < 4; i += 1) await new Promise((r) => setTimeout(r, 0));
};

/** The URL of a fetch argument. `String(input)` would stringify a `Request`
 *  through Object.prototype.toString ("[object Object]"). */
const urlOf = (input: RequestInfo | URL): string =>
  typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;

const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
  const url = urlOf(input);
  const body = url.includes('/__media-support')
    ? { audio: true, video: true, missing: [] }
    : { missing: [], slow: null };
  return { ok: true, json: async () => body } as unknown as Response;
});

describe('viewer panel — media loads only on demand', () => {
  beforeEach(() => {
    fetchMock.mockClear();
    vi.stubGlobal('fetch', fetchMock);
    // jsdom implements none of the media transport.
    HTMLMediaElement.prototype.play = vi.fn(async () => {});
    HTMLMediaElement.prototype.pause = vi.fn(function (this: HTMLMediaElement) {});
    HTMLMediaElement.prototype.load = vi.fn();
  });

  async function mountPanel(path: string) {
    const s = stub(path);
    const root = shadowRoot();
    const mod = await import('../../default-config/panel-types/viewer/main.js');
    await mod.mount(root, s.api as never);
    await flush();
    return { ...s, root, viewer: root.getElementById('viewer')! };
  }

  test('play/pause on a GIF starts or stops its animation (the space key)', async () => {
    const { handlers, root } = await mountPanel('/a.gif');
    const box = root.getElementById('gif-animate') as HTMLInputElement;
    const before = box.checked;
    await handlers.get('viewer:play-pause')!();
    expect(box.checked).toBe(!before);
    await flush(); // the GIF is shown again, moving or still
    await handlers.get('viewer:play-pause')!();
    expect(box.checked).toBe(before);
  });

  test('a video shows its poster frame, and no media element', async () => {
    const { viewer } = await mountPanel('/music/clip.mp4');
    expect(viewer.querySelector('video')).toBeNull();
    const poster = viewer.querySelector('img');
    expect(poster?.getAttribute('src')).toContain('/thumbnail?path=');
    expect(poster?.getAttribute('src')).toContain(encodeURIComponent('/music/clip.mp4'));
  });

  test('showing it probes nothing: no decoder is consulted until playback', async () => {
    await mountPanel('/music/clip.mp4');
    expect(fetchMock).not.toHaveBeenCalled();
  });

  test('the poster says how to start playing', async () => {
    const { viewer } = await mountPanel('/music/clip.mp4');
    expect(viewer.textContent).toMatch(/play/i);
  });

  test('an audio file falls back to its type glyph, still with no element', async () => {
    const { viewer } = await mountPanel('/music/song.mp3');
    expect(viewer.querySelector('audio')).toBeNull();
    expect(viewer.textContent).toContain('🎵');
  });

  test('play/pause builds the element, probes the decoders, and plays', async () => {
    const { handlers, viewer } = await mountPanel('/music/clip.mp4');
    await handlers.get('viewer:play-pause')!();
    await flush();
    const video = viewer.querySelector('video');
    expect(video?.getAttribute('src')).toContain('/fsraw?path=');
    expect(fetchMock.mock.calls.some(([url]) => urlOf(url).includes('/__media-probe'))).toBe(true);
    expect(HTMLMediaElement.prototype.play).toHaveBeenCalled();
  });

  test('clicking the poster starts it too', async () => {
    const { viewer } = await mountPanel('/music/clip.mp4');
    viewer.querySelector('button')?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    await flush();
    expect(viewer.querySelector('video')).not.toBeNull();
  });

  test('once loaded, play/pause toggles the element instead of rebuilding it', async () => {
    const { handlers, viewer } = await mountPanel('/music/clip.mp4');
    const play = handlers.get('viewer:play-pause')!;
    await play();
    await flush();
    const video = viewer.querySelector('video')!;
    Object.defineProperty(video, 'paused', { value: false, configurable: true });
    await play();
    await flush();
    expect(viewer.querySelectorAll('video')).toHaveLength(1);
    expect(HTMLMediaElement.prototype.pause).toHaveBeenCalled();
  });

  test('a decoder the machine lacks is reported when playback is asked for', async () => {
    fetchMock.mockImplementation(async (input: RequestInfo | URL) => {
      const url = urlOf(input);
      const body = url.includes('/__media-support')
        ? { audio: true, video: true, missing: [] }
        : { missing: ['H.264 decoder'], slow: null };
      return { ok: true, json: async () => body } as unknown as Response;
    });
    const { handlers, viewer } = await mountPanel('/music/clip.mp4');
    await handlers.get('viewer:play-pause')!();
    await flush();
    expect(viewer.querySelector('video')).toBeNull();
    expect(viewer.textContent).toContain('H.264 decoder');
  });
});

// A stream the probe calls too slow for the processor gets the stall watcher
// (doc "Why a stream the processor decodes warns as slow"); any other plays
// untouched — a video of still images may show no new frame for seconds.
describe('viewer panel — a frozen picture is skipped ahead', () => {
  const fastSeek = vi.fn();
  const restore: Array<() => void> = [];

  /** Replace `name` on `proto` for the test, restored afterwards. */
  function patch(proto: object, name: string, descriptor: PropertyDescriptor) {
    const before = Object.getOwnPropertyDescriptor(proto, name);
    Object.defineProperty(proto, name, { configurable: true, ...descriptor });
    restore.push(() =>
      before ? Object.defineProperty(proto, name, before) : Reflect.deleteProperty(proto, name),
    );
  }

  beforeEach(() => {
    fastSeek.mockClear();
    vi.stubGlobal('fetch', fetchMock);
    HTMLMediaElement.prototype.play = vi.fn(async () => {});
    HTMLMediaElement.prototype.load = vi.fn();
    // What WebKit has and jsdom lacks: frame callbacks, fastSeek, a layout,
    // and a playing element with data enough to play.
    patch(HTMLVideoElement.prototype, 'requestVideoFrameCallback', { value: () => 1 });
    patch(HTMLVideoElement.prototype, 'cancelVideoFrameCallback', { value: () => {} });
    patch(HTMLMediaElement.prototype, 'fastSeek', { value: fastSeek });
    patch(HTMLMediaElement.prototype, 'readyState', { get: () => 4 });
    patch(HTMLMediaElement.prototype, 'paused', { get: () => false });
    patch(HTMLMediaElement.prototype, 'duration', { get: () => 100 });
    patch(Element.prototype, 'getClientRects', { value: () => [{}] });
  });

  afterEach(() => {
    while (restore.length > 0) restore.pop()!();
  });

  function probeAnswers(slow: string | null) {
    fetchMock.mockImplementation(async (input: RequestInfo | URL) => {
      const body = urlOf(input).includes('/__media-support')
        ? { audio: true, video: true, missing: [] }
        : { missing: [], slow };
      return { ok: true, json: async () => body } as unknown as Response;
    });
  }

  async function playFrozen() {
    const s = stub('/music/clip.mp4');
    const root = shadowRoot();
    const mod = await import('../../default-config/panel-types/viewer/main.js');
    await mod.mount(root, s.api as never);
    await flush();
    await s.handlers.get('viewer:play-pause')!();
    await flush();
    // No frame is ever shown: the stub's frame callback never fires.
    await new Promise((r) => setTimeout(r, STALL_MS + 300));
    // The seeks made on this panel's video (an earlier test's panel is never
    // unmounted, and its watch goes on).
    const video = root.getElementById('viewer')!.querySelector('video');
    return fastSeek.mock.contexts.filter((context) => context === video).length;
  }

  test('a stream too slow for the processor is skipped ahead when it freezes', async () => {
    probeAnswers('slow playback expected: AV1 3840×2160 at 60 fps');
    expect(await playFrozen()).toBeGreaterThan(0);
  });

  test('a stream the processor keeps up with is never moved', async () => {
    probeAnswers(null);
    expect(await playFrozen()).toBe(0);
  });
});

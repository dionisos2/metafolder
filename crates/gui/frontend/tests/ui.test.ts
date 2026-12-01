// Panel UI helpers (panel-shim/ui.js): DOM building and Value display,
// shared by the built-in panel types (doc "The metafolder API").

import { beforeEach, describe, expect, test, vi } from 'vitest';
import { andQuery, el, field, fields, formatAge, frecency, formatScore, formatSize, formatValue, isPositionType, messageOf, valueEl, thumbnail, posterHooks, resetPosters, openPdf, pdfHooks, resetPdf, isThumbnailable, isVideoThumbnailable, fileTypeGlyph, looksLikeText, whereArg } from '../../panel-shim/ui.js';

describe('whereArg', () => {
  test('asks where with an empty line: the default is the keybinding\'s', () => {
    const arg = whereArg();
    expect(arg.name).toBe('where');
    expect(arg.complete()).toEqual(['here', 'other', 'new']);
    expect(arg).not.toHaveProperty('initial');
  });
});

describe('thumbnail', () => {
  // The helpers make the posters unless a test says the web view does.
  beforeEach(() => {
    resetPosters();
    posterHooks.decoding = () => Promise.resolve({ in_webview: false, video_percent: 10 });
  });

  test('isThumbnailable: only image extensions, case-insensitive', () => {
    expect(isThumbnailable('/a/photo.PNG')).toBe(true);
    expect(isThumbnailable('cat.jpeg')).toBe(true);
    expect(isThumbnailable('/a/movie.mkv')).toBe(false);
    expect(isThumbnailable('/a/song.mp3')).toBe(false);
    expect(isThumbnailable('/a/doc.pdf')).toBe(false);
    expect(isThumbnailable('noextension')).toBe(false);
  });

  test('isVideoThumbnailable: only video extensions, case-insensitive', () => {
    expect(isVideoThumbnailable('/a/movie.MKV')).toBe(true);
    expect(isVideoThumbnailable('clip.mp4')).toBe(true);
    expect(isVideoThumbnailable('/a/photo.png')).toBe(false);
    expect(isVideoThumbnailable('/a/song.mp3')).toBe(false);
  });

  test('builds a lazy <img> at /fsraw for an image file', () => {
    const node = thumbnail('http://gui', '/a/b c.png');
    expect(node.tagName).toBe('IMG');
    expect(node.getAttribute('loading')).toBe('lazy');
    expect(node.getAttribute('src')).toBe(`http://gui/fsraw?path=${encodeURIComponent('/a/b c.png')}`);
  });

  test('builds a lazy <img> at /thumbnail for a video (poster frame, never /fsraw)', () => {
    const node = thumbnail('http://gui', '/a/clip.mkv');
    expect(node.tagName).toBe('IMG');
    expect(node.getAttribute('loading')).toBe('lazy');
    expect(node.getAttribute('src')).toBe(
      `http://gui/thumbnail?path=${encodeURIComponent('/a/clip.mkv')}`,
    );
  });

  test('a GIF gets a still poster at /thumbnail (never the animated /fsraw first)', () => {
    const node = thumbnail('http://gui', '/a/anim.gif', { token: 't' });
    expect(node.tagName).toBe('IMG');
    expect(node.getAttribute('src')).toBe(
      `http://gui/thumbnail?path=${encodeURIComponent('/a/anim.gif')}&token=t`,
    );
  });

  test('a GIF poster failure degrades to the animated /fsraw original, then a glyph', async () => {
    const node = thumbnail('http://gui', '/a/anim.gif', { token: 't' });
    const host = document.createElement('div');
    host.append(node);
    // Poster unavailable (ffmpeg missing, or the file is outside any repo):
    // the animated original still beats a glyph.
    node.dispatchEvent(new Event('error'));
    await vi.waitFor(() =>
      expect(node.getAttribute('src')).toBe(
        `http://gui/fsraw?path=${encodeURIComponent('/a/anim.gif')}&token=t`,
      ),
    );
    // The original failed too: the usual type-glyph fallback.
    node.dispatchEvent(new Event('error'));
    expect(host.firstElementChild?.tagName).toBe('SPAN');
    expect(host.textContent).toBe('🖼️');
  });

  test('a video poster failure falls straight back to the glyph', async () => {
    const node = thumbnail('http://gui', '/a/clip.mkv');
    const host = document.createElement('div');
    host.append(node);
    node.dispatchEvent(new Event('error'));
    await vi.waitFor(() => expect(host.firstElementChild?.tagName).toBe('SPAN'));
    expect(host.textContent).toBe('🎬');
  });

  test('NEVER builds an <img> for a non-image, non-video — type glyph span instead', () => {
    const audio = thumbnail('http://gui', '/a/song.mp3');
    expect(audio.tagName).toBe('SPAN');
    expect(audio.textContent).toBe('🎵');

    const dir = thumbnail('http://gui', '/a/folder', { isDir: true });
    expect(dir.tagName).toBe('SPAN');
    expect(dir.textContent).toBe('📁');
  });

  test('a PDF gets its first page as a poster at /thumbnail (never /fsraw)', () => {
    // The server renders it with poppler out of process; an <img> pointed at
    // the PDF itself would make WebKit try to decode the file as an image.
    const node = thumbnail('http://gui', '/a/doc.pdf', { token: 't' });
    expect(node.tagName).toBe('IMG');
    expect(node.getAttribute('src')).toBe(
      `http://gui/thumbnail?path=${encodeURIComponent('/a/doc.pdf')}&token=t`,
    );
  });

  test('a PDF poster failure (no poppler) falls back to the 📕 glyph', async () => {
    const node = thumbnail('http://gui', '/a/doc.pdf');
    const host = document.createElement('div');
    host.append(node);
    node.dispatchEvent(new Event('error'));
    await vi.waitFor(() => expect(host.firstElementChild?.tagName).toBe('SPAN'));
    expect(host.textContent).toBe('📕');
  });

  test('unknown type falls back to the fileGlyph default; glyph class applied', () => {
    const node = thumbnail('http://gui', '/a/x.bin', { fileGlyph: '·', glyphClass: 'icon' });
    expect(node.tagName).toBe('SPAN');
    expect(node.textContent).toBe('·');
    expect(node.className).toBe('icon');
  });
});

// Off Linux the web view decodes (doc "Decoding media in the web view"): a
// poster the server does not have is drawn in the page and handed back.
describe('thumbnail, decoded in the web view', () => {
  const png = () => new Blob(['png'], { type: 'image/png' });
  let stored: Array<{ url: string; init: RequestInit }>;

  beforeEach(() => {
    resetPosters();
    stored = [];
    posterHooks.decoding = () => Promise.resolve({ in_webview: true, video_percent: 25 });
    posterHooks.store = (url: string, init: RequestInit) => {
      stored.push({ url, init });
      return Promise.resolve();
    };
    URL.createObjectURL = vi.fn(() => 'blob:poster');
    URL.revokeObjectURL = vi.fn();
  });

  test('a missing video poster is drawn, shown, and handed back to the server', async () => {
    const drawn: unknown[] = [];
    posterHooks.draw = (kind: string, src: string, percent: number) => {
      drawn.push([kind, src, percent]);
      return Promise.resolve(png());
    };
    const node = thumbnail('http://gui', '/a/clip.mkv', { token: 't' });
    node.dispatchEvent(new Event('error'));

    await vi.waitFor(() => expect(node.getAttribute('src')).toBe('blob:poster'));
    // Drawn from the file itself, at the configured position.
    expect(drawn).toEqual([
      ['video', `http://gui/fsraw?path=${encodeURIComponent('/a/clip.mkv')}&token=t`, 25],
    ]);
    // Kept with the header token, never one in the URL.
    expect(stored).toHaveLength(1);
    expect(stored[0].url).toBe(`http://gui/thumbnail?path=${encodeURIComponent('/a/clip.mkv')}`);
    expect(stored[0].init.method).toBe('POST');
    expect(stored[0].init.headers).toEqual({ Authorization: 'Bearer t' });
    expect(stored[0].init.body).toBeInstanceOf(Blob);
  });

  test('a GIF is drawn as a still too', async () => {
    const kinds: string[] = [];
    posterHooks.draw = (kind: string) => {
      kinds.push(kind);
      return Promise.resolve(png());
    };
    const node = thumbnail('http://gui', '/a/anim.gif', { token: 't' });
    node.dispatchEvent(new Event('error'));
    await vi.waitFor(() => expect(node.getAttribute('src')).toBe('blob:poster'));
    expect(kinds).toEqual(['image']);
  });

  test('a video the web view cannot draw gets its glyph, and is not tried again', async () => {
    let tries = 0;
    posterHooks.draw = () => {
      tries += 1;
      return Promise.resolve(null);
    };
    for (let round = 0; round < 2; round += 1) {
      const host = document.createElement('div');
      const node = thumbnail('http://gui', '/a/clip.wmv', { token: 't' });
      host.append(node);
      node.dispatchEvent(new Event('error'));
      await vi.waitFor(() => expect(host.textContent).toBe('🎬'));
    }
    expect(tries).toBe(1);
    expect(stored).toHaveLength(0);
  });

  test('a GIF the web view cannot draw still falls back to the animated original', async () => {
    posterHooks.draw = () => Promise.resolve(null);
    const node = thumbnail('http://gui', '/a/anim.gif', { token: 't' });
    node.dispatchEvent(new Event('error'));
    await vi.waitFor(() =>
      expect(node.getAttribute('src')).toBe(
        `http://gui/fsraw?path=${encodeURIComponent('/a/anim.gif')}&token=t`,
      ),
    );
  });

  test("a PDF's poster is drawn too, from its bytes", async () => {
    const drawn: unknown[] = [];
    posterHooks.draw = (kind: string, src: string) => {
      drawn.push([kind, src]);
      return Promise.resolve(png());
    };
    const node = thumbnail('http://gui', '/a/doc.pdf', { token: 't' });
    node.dispatchEvent(new Event('error'));
    await vi.waitFor(() => expect(node.getAttribute('src')).toBe('blob:poster'));
    expect(drawn).toEqual([
      ['document', `http://gui/fsraw?path=${encodeURIComponent('/a/doc.pdf')}&token=t`],
    ]);
    expect(stored).toHaveLength(1);
  });

  test('a grid draws two posters at a time, not one per tile at once', async () => {
    let running = 0;
    let most = 0;
    const release: Array<() => void> = [];
    posterHooks.draw = () => {
      running += 1;
      most = Math.max(most, running);
      return new Promise((resolve) => {
        release.push(() => {
          running -= 1;
          resolve(png());
        });
      });
    };
    const nodes = [1, 2, 3, 4, 5].map((n) => thumbnail('http://gui', `/a/${n}.mp4`, { token: 't' }));
    for (const node of nodes) node.dispatchEvent(new Event('error'));
    await vi.waitFor(() => expect(release).toHaveLength(2));
    while (release.length > 0) {
      release.shift()?.();
      await new Promise((resolve) => setTimeout(resolve, 0));
    }
    await vi.waitFor(() => expect(nodes.every((n) => n.getAttribute('src') === 'blob:poster')).toBe(true));
    expect(most).toBe(2);
  });
});

// PDF.js runs in a frame of opaque origin (doc "Decoding media in the web
// view"): the panel hands it a PDF's bytes and gets pictures back. jsdom loads
// no frame, so the tests answer in its place.
describe('openPdf, PDF.js in its sandboxed frame', () => {
  const frame = () => document.querySelector('iframe') as HTMLIFrameElement;
  /** What the panel posted to the frame. */
  let posted: Array<{ message: Record<string, unknown>; transfer: unknown[] }>;
  const answer = (data: unknown, source: unknown = frame().contentWindow) =>
    window.dispatchEvent(new MessageEvent('message', { data, source: source as Window }));
  const last = () => posted[posted.length - 1].message;

  beforeEach(() => {
    resetPdf();
    document.body.replaceChildren();
    posted = [];
    pdfHooks.bytes = () => Promise.resolve(new ArrayBuffer(8));
    pdfHooks.timeoutMs = 30_000;
  });

  /** Opens `/a/doc.pdf` and plays the frame's part up to the open answer. */
  async function opened(pages = 3) {
    const opening = openPdf('http://gui', '/a/doc.pdf', 't');
    await vi.waitFor(() => expect(frame()).toBeTruthy());
    vi.spyOn(frame().contentWindow!, 'postMessage').mockImplementation(((
      message: Record<string, unknown>,
      _origin: string,
      transfer: unknown[] = [],
    ) => void posted.push({ message, transfer })) as never);
    answer({ ready: true });
    await vi.waitFor(() => expect(posted).toHaveLength(1));
    answer({ id: last().id, doc: 7, pages });
    return opening;
  }

  test('the frame is sandboxed, served by the GUI, and holds no token', async () => {
    const pdf = await opened();
    expect(frame().getAttribute('sandbox')).toBe('allow-scripts');
    expect(frame().getAttribute('src')).toBe('http://gui/__pdf/frame.html');
    expect(pdf?.pages).toBe(3);
    // The bytes are handed over, read with the token the frame never sees.
    expect(posted[0].message.op).toBe('open');
    expect(posted[0].transfer).toEqual([posted[0].message.bytes]);
  });

  test('a page comes back as a picture', async () => {
    const pdf = (await opened())!;
    const png = new Blob(['png'], { type: 'image/png' });
    const page = pdf.page(2, { width: 320 });
    await vi.waitFor(() => expect(posted).toHaveLength(2));
    expect(last()).toMatchObject({ op: 'page', doc: 7, page: 2, width: 320 });
    answer({ id: last().id, png });
    expect(await page).toBe(png);
  });

  test('a message from anything but the frame is no answer', async () => {
    const pdf = (await opened())!;
    const page = pdf.page(1, { scale: 2 });
    await vi.waitFor(() => expect(posted).toHaveLength(2));
    answer({ id: last().id, png: 'forged' }, window);
    answer({ id: last().id, error: 'cannot draw' });
    await expect(page).rejects.toThrow('cannot draw');
  });

  test('a PDF the frame cannot open is no document', async () => {
    const opening = openPdf('http://gui', '/a/doc.pdf', 't');
    await vi.waitFor(() => expect(frame()).toBeTruthy());
    vi.spyOn(frame().contentWindow!, 'postMessage').mockImplementation(((
      message: Record<string, unknown>,
    ) => void posted.push({ message, transfer: [] })) as never);
    answer({ ready: true });
    await vi.waitFor(() => expect(posted).toHaveLength(1));
    answer({ id: last().id, error: 'Invalid PDF structure' });
    expect(await opening).toBeNull();
  });

  test('a frame that stops answering is replaced', async () => {
    const pdf = (await opened())!;
    pdfHooks.timeoutMs = 20;
    const stuck = frame();
    await expect(pdf.page(1, { scale: 1 })).rejects.toThrow();
    expect(stuck.isConnected).toBe(false);
  });
});

describe('fileTypeGlyph', () => {
  test('maps common file types to dedicated emoji', () => {
    expect(fileTypeGlyph('/a/clip.mkv')).toBe('🎬');
    expect(fileTypeGlyph('song.MP3')).toBe('🎵');
    expect(fileTypeGlyph('photo.png')).toBe('🖼️');
    expect(fileTypeGlyph('doc.pdf')).toBe('📕');
    expect(fileTypeGlyph('archive.zip')).toBe('🗜️');
    expect(fileTypeGlyph('sheet.xlsx')).toBe('📊');
  });

  test('unknown extensions return the fallback (default 📄)', () => {
    expect(fileTypeGlyph('mystery.bin')).toBe('📄');
    expect(fileTypeGlyph('noextension')).toBe('📄');
    expect(fileTypeGlyph('thing.bin', '·')).toBe('·');
  });
});

describe('el', () => {
  test('creates an element with properties and text children', () => {
    const div = el('div', { class: 'box', id: 'main' }, 'hello');
    expect(div.tagName).toBe('DIV');
    expect(div.className).toBe('box');
    expect(div.id).toBe('main');
    expect(div.textContent).toBe('hello');
  });

  test('class accepts an array and drops falsy entries', () => {
    // Typed, not literal `false`: this is the `index === cursor && 'cursor'`
    // shape every panel writes, and a literal would just be constant-folded.
    const active: boolean = false;
    const row = el('tr', { class: ['row', active && 'cursor', 'checked', null] });
    expect(row.className).toBe('row checked');
  });

  test('on* props attach event listeners', () => {
    const onClick = vi.fn();
    const button = el('button', { onclick: onClick }, 'ok');
    button.click();
    expect(onClick).toHaveBeenCalledOnce();
  });

  test('IDL properties are assigned, unknown keys become attributes', () => {
    const td = el('td', { colSpan: 4, 'data-uuid': 'abc' });
    expect(td.colSpan).toBe(4);
    expect(td.getAttribute('data-uuid')).toBe('abc');
    const input = el('input', { type: 'checkbox', checked: true, disabled: true });
    expect(input.checked).toBe(true);
    expect(input.disabled).toBe(true);
  });

  test('children: arrays are flattened, null/undefined/false skipped', () => {
    const items = ['a', 'b'].map((text) => el('li', {}, text));
    const list = el('ul', {}, items, null, undefined, false, el('li', {}, 'c'));
    expect([...list.children].map((c) => c.textContent)).toEqual(['a', 'b', 'c']);
  });

  test('child elements are appended in order around text', () => {
    const p = el('p', {}, 'see ', el('strong', {}, 'this'), ' now');
    expect(p.textContent).toBe('see this now');
    expect(p.querySelector('strong')?.textContent).toBe('this');
  });
});

describe('formatValue', () => {
  test('scalars are stringified', () => {
    expect(formatValue({ type: 'string', value: 'jazz' })).toBe('jazz');
    expect(formatValue({ type: 'int', value: 5 })).toBe('5');
    expect(formatValue({ type: 'bool', value: false })).toBe('false');
    expect(formatValue({ type: 'datetime', value: '2024-03-15T10:30:00Z' })).toBe(
      '2024-03-15T10:30:00Z',
    );
  });

  test('nothing is the explicit-absence symbol', () => {
    expect(formatValue({ type: 'nothing' })).toBe('∅');
  });

  test('refs and structured values', () => {
    expect(formatValue({ type: 'ref', value: 'deadbeef' })).toBe('deadbeef');
    expect(formatValue({ type: 'tree_ref', value: { parent: 'abc', name: 'x.mp3' } })).toBe(
      'abc / x.mp3',
    );
    expect(formatValue({ type: 'tree_ref', value: { parent: null, name: '' } })).toBe(
      '(root) / ',
    );
    expect(formatValue({ type: 'externalref', value: { repo: 'r1', metarecord: 'e1' } })).toBe(
      'r1 :: e1',
    );
  });
});

describe('valueEl', () => {
  test('scalars and nothing render as plain text, no link', () => {
    const node = valueEl({ type: 'string', value: 'jazz' }, vi.fn());
    expect(node.textContent).toBe('jazz');
    expect(node.querySelector('a')).toBeNull();
    expect(valueEl({ type: 'nothing' }, vi.fn()).textContent).toBe('∅');
  });

  test('ref and refbase are links opening the target entry', () => {
    const onOpen = vi.fn();
    const node = valueEl({ type: 'ref', value: 'deadbeef'.repeat(4) }, onOpen);
    const link = node.querySelector('a');
    expect(link?.textContent).toBe('deadbeef'.repeat(4));
    link?.click();
    expect(onOpen).toHaveBeenCalledWith('deadbeef'.repeat(4), null);

    const base = valueEl({ type: 'refbase', value: 'abcd1234' }, onOpen);
    base.querySelector('a')?.click();
    expect(onOpen).toHaveBeenCalledWith('abcd1234', null);
  });

  test('tree_ref: the parent uuid is a link, the name is text', () => {
    const onOpen = vi.fn();
    const node = valueEl({ type: 'tree_ref', value: { parent: 'abc', name: 'x.mp3' } }, onOpen);
    expect(node.textContent).toBe('abc / x.mp3');
    const link = node.querySelector('a');
    expect(link?.textContent).toBe('abc');
    link?.click();
    expect(onOpen).toHaveBeenCalledWith('abc', null);
  });

  test('tree_ref with a null parent has no link', () => {
    const node = valueEl({ type: 'tree_ref', value: { parent: null, name: 'root-child' } }, vi.fn());
    expect(node.textContent).toBe('(root) / root-child');
    expect(node.querySelector('a')).toBeNull();
  });

  test('externalref: the metarecord is a link carrying its repo', () => {
    const onOpen = vi.fn();
    const node = valueEl({ type: 'externalref', value: { repo: 'r1', metarecord: 'e1' } }, onOpen);
    expect(node.textContent).toBe('r1 :: e1');
    const link = node.querySelector('a');
    expect(link?.textContent).toBe('e1');
    link?.click();
    expect(onOpen).toHaveBeenCalledWith('e1', 'r1');
  });

  test('clicking a link does not navigate (default prevented)', () => {
    const node = valueEl({ type: 'ref', value: 'abc' }, vi.fn());
    const event = new MouseEvent('click', { cancelable: true, bubbles: true });
    node.querySelector('a')?.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
  });
});

describe('field', () => {
  // Typed, so the literal `type` tags narrow to the Value union rather than
  // widening to `string`.
  const entry: Metafolder.Metarecord = {
    uuid: 'u1',
    fields: [
      { name: 'genre', value: { type: 'string', value: 'jazz' } },
      { name: 'genre', value: { type: 'string', value: 'bebop' } },
      { name: 'rating', value: { type: 'int', value: 5 } },
    ],
  };

  test('returns the first field with the given name (multi-map)', () => {
    expect(field(entry, 'genre')?.value).toEqual({ type: 'string', value: 'jazz' });
    expect(field(entry, 'rating')?.value).toEqual({ type: 'int', value: 5 });
  });

  test('returns undefined when absent or fields are missing', () => {
    expect(field(entry, 'missing')).toBeUndefined();
    expect(field({ uuid: 'u2' }, 'genre')).toBeUndefined();
  });

  test('fields returns every row of a multi-map field, in order', () => {
    expect(fields(entry, 'genre').map((f) => f.value)).toEqual([
      { type: 'string', value: 'jazz' },
      { type: 'string', value: 'bebop' },
    ]);
    expect(fields(entry, 'rating')).toHaveLength(1);
    expect(fields(entry, 'missing')).toEqual([]);
    expect(fields({ uuid: 'u2' }, 'genre')).toEqual([]);
  });
});

describe('looksLikeText', () => {
  /** @param {string} s */
  const utf8 = (s: string) => new TextEncoder().encode(s);

  test('plain ASCII / UTF-8 text is text', () => {
    expect(looksLikeText(utf8('hello world\n'))).toBe(true);
    // A .cmake / .tid / extensionless script body: still just text.
    expect(looksLikeText(utf8('cmake_minimum_required(VERSION 3.10)\n'))).toBe(true);
    // Non-ASCII UTF-8 (accents, emoji) has high bytes but no NUL.
    expect(looksLikeText(utf8('café — déjà vu 🎬\n'))).toBe(true);
  });

  test('latin-1 text (high bytes, no NUL) is text', () => {
    // "café" in latin-1: 0xE9 for é, never a NUL.
    expect(looksLikeText(new Uint8Array([0x63, 0x61, 0x66, 0xe9, 0x0a]))).toBe(true);
  });

  test('an empty file is text (renders as an empty preview, not "no preview")', () => {
    expect(looksLikeText(new Uint8Array([]))).toBe(true);
  });

  test('a NUL byte marks binary', () => {
    // The canonical binary signal: a PNG header carries a NUL immediately.
    expect(looksLikeText(new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00]))).toBe(
      false,
    );
    // UTF-16 text is *not* recognised here (NUL every other byte); it is meant
    // to be caught upstream by the explicit-extension fast path instead.
    expect(looksLikeText(new Uint8Array([0x68, 0x00, 0x69, 0x00]))).toBe(false);
  });

  test('the NUL scan is bounded: a NUL past the sniff window does not flip a long text prefix', () => {
    const big = new Uint8Array(20000).fill(0x41); // 'A' repeated
    big[19000] = 0x00; // NUL only well past the 8 KiB sniff window
    expect(looksLikeText(big)).toBe(true);
  });
});

describe('ui formatting helpers', () => {
  test('messageOf reads an Error, and stringifies anything else', () => {
    expect(messageOf(new Error('boom'))).toBe('boom');
    expect(messageOf('plain')).toBe('plain');
    expect(messageOf(42)).toBe('42');
  });

  test('formatSize scales by 1024', () => {
    expect(formatSize(512)).toBe('512B');
    expect(formatSize(2048)).toBe('2.0K');
    expect(formatSize(5 * 1024 * 1024)).toBe('5.0M');
    expect(formatSize(3 * 1024 ** 3)).toBe('3.0G');
  });

  test('formatAge picks the coarsest unit', () => {
    const now = 1_000_000_000_000;
    expect(formatAge(now - 5_000, now)).toBe('5s ago');
    expect(formatAge(now - 120_000, now)).toBe('2m ago');
    expect(formatAge(now - 3 * 3_600_000, now)).toBe('3h ago');
    expect(formatAge(now - 2 * 86_400_000, now)).toBe('2d ago');
    // A clock skew (future timestamp) never goes negative.
    expect(formatAge(now + 10_000, now)).toBe('0s ago');
  });
});

describe('frecency (doc "Frecent folders")', () => {
  const now = 1_000_000_000_000;
  const at = (ms: number) => new Date(now - ms).toISOString();
  const HOUR = 3_600_000;

  test("the rank, weighted by the last view's age: an hour ×4, a day ×2, a week ×½, older ×¼", () => {
    expect(frecency(3, at(10 * 60_000), now)).toBe(12);
    expect(frecency(3, at(5 * HOUR), now)).toBe(6);
    expect(frecency(3, at(3 * 24 * HOUR), now)).toBe(1.5);
    expect(frecency(3, at(30 * 24 * HOUR), now)).toBe(0.75);
  });

  test('a score is shown to one decimal', () => {
    expect(formatScore(4)).toBe('4');
    expect(formatScore(3.25)).toBe('3.3');
    expect(formatScore(0.04)).toBe('0');
  });
});

describe('hierarchy_ref (doc "Hierarchy references")', () => {
  test('a hierarchy_ref reads as a tree_ref does, one row per parent', () => {
    const value = { type: 'hierarchy_ref', value: { parent: 'p1', name: 'maraton' } } as never;
    expect(formatValue(value)).toBe('p1 / maraton');
    expect(formatValue({ type: 'hierarchy_ref', value: { parent: null, name: 'sport' } } as never)).toBe(
      '(root) / sport',
    );
  });

  test('both position types are positions', () => {
    expect(isPositionType('tree_ref')).toBe(true);
    expect(isPositionType('hierarchy_ref')).toBe(true);
    expect(isPositionType('ref')).toBe(false);
    expect(isPositionType(undefined)).toBe(false);
  });

  test('the parent of a hierarchy_ref is a link', () => {
    const opened: string[] = [];
    const node = valueEl(
      { type: 'hierarchy_ref', value: { parent: 'p1', name: 'maraton' } } as never,
      (uuid) => opened.push(uuid),
    );
    (node.querySelector('a') as HTMLAnchorElement).click();
    expect(opened).toEqual(['p1']);
  });
});

describe('andQuery', () => {
  test('adds a term to the top-level AND', () => {
    expect(andQuery('', 'a = 1')).toBe('a = 1');
    expect(andQuery('a = 1', 'b = 2')).toBe('a = 1 AND b = 2');
  });

  test('parenthesizes either side holding a top-level OR', () => {
    expect(andQuery('a = 1 OR b = 2', 'c = 3')).toBe('(a = 1 OR b = 2) AND c = 3');
    expect(andQuery('c = 3', 'a = 1 OR b = 2')).toBe('c = 3 AND (a = 1 OR b = 2)');
  });

  test('leaves out a term the query already holds', () => {
    expect(andQuery('a = 1 AND b = 2', 'b = 2')).toBe('a = 1 AND b = 2');
    expect(andQuery('a = 1', 'a = 1 AND b = 2')).toBe('a = 1 AND b = 2');
  });
});

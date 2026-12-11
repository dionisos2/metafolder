// viewer panel: media/text preview of the active path from selected_paths
// (doc "viewer panel"). Files are streamed by the GUI server's
// /fsraw endpoint (HTTP Range supported, so audio/video can seek).
// When the active path is a directory, its contents are shown as a
// thumbnail grid the user can click into (drill-in, with a way up), and the
// views shown are a browser's history, back and forward (view-history.js) —
// the panel's history of `history:prev self`.

import {
  byId,
  childrenQuery,
  decoding,
  el,
  isBytePath,
  looksLikeText,
  messageOf,
  nodeFieldOf,
  openPdf,
  pathQuery,
  pathText,
  samePath,
  thumbnail,
  treeNameOf,
} from '/__ui.js';

/** A path, exact (doc "Tree names"): shown by its text, acted on as it is.
 *  @typedef {Metafolder.WirePath} Path */
import { createPagedList } from '/__paged-list.js';
import { fileMenuItems, parentDir, underRoot } from '/__file-actions.js';
import {
  SAVE_INTERVAL_MS,
  MIN_DELTA,
  SEEK_STEP,
  SEEK_STEP_LONG,
  VOLUME_STEP,
  playbackAction,
  resumeTarget,
  formatPosition,
  seekTarget,
  nextSpeed,
  nextVolume,
  loadPosition,
  savePosition,
  clearPosition,
} from './playback.js';
import { watchStalls } from './catch-up.js';
import { fetchMounts, offlineMountFor, relativeTo, unavailableLabel } from '/__mounts.js';
import {
  PLAY_OPTIONS,
  createPlaylist,
  gifDurationMs,
  parsePlayArgs,
  stepFor,
} from './slideshow.js';
import { editableText, encodeEdited } from './textedit.js';
import { createViewHistory, restoreView } from './view-history.js';

// What a file is shown as comes from its content, not its name
// (doc "GUI file endpoints"): the GUI reads the kind from the file's first
// bytes (`fs.stat().kind`) — image, gif, video, audio or document. Text has no
// magic bytes, so it is what is left, decided below.
//
// The viewer limits come from the GUI config (`[panel-defaults.viewer]`), read
// in `mount`.

// What the media poster says, before the volume note it may carry.
const POSTER_HINT = '\u25b6 play (space) \u2014 the player loads on demand';

// How long the previous file may stay under the new path before the panel says
// it is loading: long enough that walking a list never flashes the note, short
// enough that a slow read does not pass the previous file off as the new one
// (the grace of the "working" indicator, doc "Status bar and task bar").
const LOADING_GRACE_MS = 300;

/** A value of `[panel-defaults.viewer]` the panel cannot use stops it, and it
 *  shows the error (doc "No runtime fallback").
 *  @param {string} key @param {string} expected @param {unknown} got */
function invalid(key, expected, got) {
  return new Error(`[panel-defaults.viewer] ${key} in gui/config.toml must be ${expected}, got ${JSON.stringify(got)}`);
}

/** The known text extensions: a *fast path* to the text preview (not the only
 *  way in). A file with one of these is always rendered as text — this is also
 *  how encodings the content sniff rejects still preview (UTF-16 holds NULs).
 *  Any other extension (including none) is decided by `looksLikeText` on its
 *  bytes, so `.tid`/`.cmake`/an extensionless script need not be listed.
 *  @param {unknown} configured */
function extensionSet(configured) {
  if (!Array.isArray(configured) || configured.some((e) => typeof e !== 'string')) {
    throw invalid('text-extensions', 'an array of strings', configured);
  }
  return new Set(configured.map((e) => e.toLowerCase()));
}

/** @param {unknown} configured @param {string} key */
function positiveNumber(configured, key) {
  if (typeof configured === 'number' && Number.isFinite(configured) && configured > 0) {
    return configured;
  }
  throw invalid(key, 'a positive number', configured);
}

/** @param {unknown} configured @param {string} key */
function nonNegativeNumber(configured, key) {
  if (typeof configured === 'number' && Number.isFinite(configured) && configured >= 0) {
    return configured;
  }
  throw invalid(key, 'a number that is not negative', configured);
}

/**
 * Where "up one level" lands (doc "viewer panel"): out of a drilled-in
 * listing, or — when the panel is following the selection — into the folder
 * holding the previewed file, so Backspace browses upwards the way it does in
 * the file manager rather than being a dead end.
 *
 * `move: false` = nowhere to go (nothing shown, or already at "/");
 * `path: null` = the walk reached the selected path, so follow the selection
 * again instead of holding a drill-in of our own.
 *
 * @param {Path|null} local the drill-in path, or null while following
 * @param {Path|undefined} selectedPath the followed selection's path
 * @returns {{move: false} | {move: true, path: Path|null}}
 */
export function backTarget(local, selectedPath) {
  const current = local ?? selectedPath;
  if (!current || pathText(current) === '') return { move: false };
  const parent = parentDir(current);
  if (samePath(parent, current)) return { move: false }; // at the filesystem root
  const back = selectedPath !== undefined && samePath(parent, selectedPath);
  return { move: true, path: back ? null : parent };
}

/**
 * The metarecord the selection points at, as metarecord-list publishes it.
 * @typedef {{uuid: string, repo: string, auto?: boolean}} Selected
 *
 * Position tracking of the mounted <video>: `stored` mirrors the field's value
 * so a redundant write can be skipped.
 * @typedef {{media: HTMLMediaElement, repo: string, uuid: string,
 *            stored: number|null, timer: ReturnType<typeof setInterval>|null}} Playback
 *
 * @param {ShadowRoot} root @param {MetafolderApi} metafolder
 */
export async function mount(root, metafolder) {
  const { workspace, fs, commands, daemon, statusBar } = metafolder;
  // Directory grid: render this many thumbnails per window (more on scroll), so
  // opening a folder with thousands of files does not build/load them all at once.
  const dirPage = metafolder.pageSize;
  const statusMessageMs = metafolder.settings.statusMessageMs;
  // The text fast path and the viewer's limits (GUI config
  // `[panel-defaults.viewer]`).
  const { defaults } = metafolder;
  const text = extensionSet(defaults.textExtensions);
  const documentDpi = positiveNumber(defaults.documentDpi, 'document-dpi');
  const textPreviewLimit = positiveNumber(defaults.textPreviewLimit, 'text-preview-limit');
  const zoomStep = positiveNumber(defaults.zoomStep, 'zoom-step');
  const zoomMin = positiveNumber(defaults.zoomMin, 'zoom-min');
  const zoomMax = positiveNumber(defaults.zoomMax, 'zoom-max');
  // The slideshow's waits (doc "Slideshow").
  const slideshowImageMs =
    positiveNumber(defaults.slideshowImageSeconds, 'slideshow-image-seconds') * 1000;
  const slideshowGifMs =
    positiveNumber(defaults.slideshowGifSeconds, 'slideshow-gif-seconds') * 1000;
  const slideshowGapMs =
    nonNegativeNumber(defaults.slideshowGapSeconds, 'slideshow-gap-seconds') * 1000;
  // Back and forward through the views shown (doc "viewer panel").
  const history = createViewHistory({
    limit: positiveNumber(defaults.historySize, 'history-size'),
  });

  /** @type {Path[]} the selection followed, exact */
  let paths = [];
  let activeIndex = 0;
  // The metarecord the selection points at ({ uuid, repo }), published by
  // metarecord-list alongside selected_paths. It is what the playback position
  // is stored on — so it only applies while the viewer follows the selection
  // (a drill-in path has no metarecord in hand).
  /** @type {Selected|null} */
  let selected = null;
  // The workspace's repository, read with the selection: what the file actions
  // of the right-click menu need (the trash is a repository's), whether or not
  // the file shown has a metarecord.
  /** @type {string|null} */
  let activeRepo = null;
  /** @type {string|null} uuid last recorded in the recently-viewed list, so
   *  following the same selection again (or a re-render) does not churn the
   *  list. */
  let lastViewedUuid = null;
  /** @type {Path|null} Local drill-in path: set when the user clicks into a
   *  directory's listing, overriding the selection until it changes.
   *  null = follow the selection. */
  let localPath = null;
  // A selection with no file but a place in a tree — a tag in its hierarchy —
  // shows that node's children (doc "viewer panel").
  // `nodeTrail` is the walk below the selected node, each click on a child one
  // step further; `shownNode` what the path bar names, once read.
  /** @type {{uuid: string, name: string}[]} */
  let nodeTrail = [];
  /** @type {{uuid: string, repo: string}|null} A node the selection has left,
   *  shown again by going back to it: shown in place of the selection, as
   *  `localPath` is, until the selection changes. */
  let localNode = null;
  /** @type {{field: string, path: string}|null} */
  let shownNode = null;
  // Bumped on every renderViewer() call so a previous render's pending async
  // work (notably the media stall timer / probe) cannot write into the viewer
  // after the shown path has changed.
  let renderGeneration = 0;

  const pathBar = byId(root, 'path-bar');
  const viewer = byId(root, 'viewer');
  const dirFooter = byId(root, 'dir-footer');
  const mediaToolbar = byId(root, 'media-toolbar');
  const mediaWarning = byId(root, 'media-warning');
  const zoomLabel = byId(root, 'zoom-label');
  const resumeHint = byId(root, 'resume-hint');
  const docPager = byId(root, 'doc-pager');
  const pageLabel = byId(root, 'page-label');
  const gifAnimateWrap = byId(root, 'gif-animate-wrap');
  const gifAnimateBox = byId(root, 'gif-animate', HTMLInputElement);
  const textToolbar = byId(root, 'text-toolbar');
  const textEditBox = byId(root, 'text-edit', HTMLInputElement);
  const textSave = byId(root, 'text-save', HTMLButtonElement);
  const textReload = byId(root, 'text-reload', HTMLButtonElement);
  const textNote = byId(root, 'text-note');

  // GIFs are shown as a still of their first frame unless this is on (the
  // toolbar checkbox, visible only while a GIF is previewed).
  let animateGifs = false;
  /** @type {string|null} Blob URL of the current still frame, revoked when the
   *  view moves on. */
  let staticGifUrl = null;

  function revokeStaticGif() {
    if (staticGifUrl !== null) URL.revokeObjectURL(staticGifUrl);
    staticGifUrl = null;
  }

  // Still copy of an animated image: createImageBitmap uses the format's
  // default (first) frame, drawn onto a canvas and served as a blob URL — an
  // ordinary <img> for the zoom machinery, minus the animation.
  /** @param {string} url @returns {Promise<string>} a blob URL */
  async function staticFirstFrame(url) {
    const response = await fetch(url);
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const bitmap = await createImageBitmap(await response.blob());
    const canvas = document.createElement('canvas');
    canvas.width = bitmap.width;
    canvas.height = bitmap.height;
    canvas.getContext('2d')?.drawImage(bitmap, 0, 0);
    bitmap.close();
    /** @type {Blob|null} */
    const blob = await new Promise((resolve) => canvas.toBlob(resolve));
    if (!blob) throw new Error('cannot rasterize the image');
    return URL.createObjectURL(blob);
  }

  // Volume/mute are panel state, not the media element's. The element only
  // exists while something plays, so a level living on it could only ever be
  // set *after* the sound had already come out — and a video that starts at
  // full blast has already made the noise by the time you can turn it down.
  // Held here instead, they are settable in front of the poster, applied to
  // each element as it is built, and kept across files like the zoom below.
  let volume = 1;
  let muted = false;

  // Zoom state, kept across files so a chosen level persists while browsing.
  // 'fit' fills the available box (aspect preserved); 'manual' shows the media
  // at `zoomFactor` × its natural pixel size. zoomTarget is the currently
  // zoomable <img>/<video>, or null when the view is text/audio/a directory.
  let zoomMode = 'fit';
  let zoomFactor = 1;
  /** @type {HTMLImageElement|HTMLVideoElement|null} */
  let zoomTarget = null;
  /** @type {(() => void)|null} Detaches the current directory grid's scroll
   *  listener; called before the next render so an old folder's pager cannot
   *  keep firing. */
  let detachDirScroll = null;

  /** @param {Path} path */
  function rawUrl(path) {
    const auth = metafolder.sessionToken
      ? `&token=${encodeURIComponent(metafolder.sessionToken)}`
      : '';
    return `${metafolder.guiServer}/fsraw?${pathQuery(path)}${auth}`;
  }

  /**
   * The document being previewed, or null when the view holds anything else.
   * `img` is kept so turning a page is an image swap rather than a re-render:
   * the element stays the zoom target, so a zoom the user set survives the
   * page turn (and the viewer does not flash). `pdf` is set where the web view
   * draws the pages (PDF.js in its frame), `shown` the picture it last drew.
   *
   * @typedef {{path: Path, page: number, pages: number, img: HTMLImageElement,
   *            pdf: import('/__ui.js').PdfDocument|null, shown: string|null}} DocumentView
   * @type {DocumentView|null}
   */
  let document_ = null;

  /** Lets the document go: its pages in PDF.js, its last picture. */
  function closeDocument() {
    if (document_?.pdf) document_.pdf.close();
    if (document_?.shown) URL.revokeObjectURL(document_.shown);
    document_ = null;
  }

  /** @param {Path} path @param {number} page */
  function documentUrl(path, page) {
    const auth = metafolder.sessionToken
      ? `&token=${encodeURIComponent(metafolder.sessionToken)}`
      : '';
    return `${metafolder.guiServer}/document?${pathQuery(path)}` +
      `&page=${page}&dpi=${documentDpi}${auth}`;
  }

  /** @param {string} text */
  function placeholder(text) {
    clearZoomTarget();
    viewer.replaceChildren(el('p', { class: 'placeholder' }, text));
  }

  // A playback-quality warning shown above the viewer, or null to clear it.
  // Unlike `placeholder`, this does not replace the preview: the file does
  // play, it just plays badly, and hiding it would be worse than the warning.
  // A slow one offers to re-encode the file (doc "Re-encoding a video"): the
  // command asks the codec and the size, and acts on what is shown.
  /** @param {string|null} text @param {boolean} [reencode] */
  function setMediaWarning(text, reencode = false) {
    mediaWarning.replaceChildren(text ?? '');
    if (text !== null && reencode) {
      const button = el('button', { type: 'button', title: 'media:reencode' }, 'Re-encode…');
      button.addEventListener('click', () => {
        button.blur();
        void metafolder.commands.invoke(['media:reencode']);
      });
      mediaWarning.append(' ', button);
    }
    mediaWarning.hidden = text === null;
  }

  // --- Zoom -----------------------------------------------------------------

  /** @param {HTMLImageElement|HTMLVideoElement} elem */
  function naturalSize(elem) {
    return elem instanceof HTMLVideoElement
      ? { w: elem.videoWidth, h: elem.videoHeight }
      : { w: elem.naturalWidth, h: elem.naturalHeight };
  }

  // Run fn once the media reports its intrinsic dimensions (needed before a
  // manual pixel size can be computed).
  /** @param {HTMLImageElement|HTMLVideoElement} elem @param {() => void} fn */
  function onceReady(elem, fn) {
    elem.addEventListener(elem instanceof HTMLVideoElement ? 'loadedmetadata' : 'load', fn, {
      once: true,
    });
  }

  function updateToolbar() {
    mediaToolbar.hidden = zoomTarget === null;
    if (zoomTarget === null) return;
    zoomLabel.textContent = zoomMode === 'fit' ? 'Fit' : `${Math.round(zoomFactor * 100)}%`;
  }

  function applyZoom() {
    const elem = zoomTarget;
    if (!elem) return;
    elem.classList.toggle('zoom-fit', zoomMode === 'fit');
    elem.classList.toggle('zoom-manual', zoomMode === 'manual');
    if (zoomMode === 'fit') {
      elem.style.width = '';
      elem.style.height = '';
    } else {
      const nat = naturalSize(elem);
      if (!nat.w || !nat.h) {
        // Dimensions not loaded yet: re-apply when they arrive.
        onceReady(elem, applyZoom);
        return;
      }
      elem.style.width = `${Math.round(nat.w * zoomFactor)}px`;
      elem.style.height = `${Math.round(nat.h * zoomFactor)}px`;
    }
    updateToolbar();
  }

  // Make `elem` the zoom target and render it at the current zoom state.
  /** @param {HTMLImageElement|HTMLVideoElement} elem */
  function setZoomTarget(elem) {
    zoomTarget = elem;
    applyZoom();
  }

  function clearZoomTarget() {
    zoomTarget = null;
    if (mediaToolbar) mediaToolbar.hidden = true;
  }

  // The on-screen scale of the target right now (used to start a manual zoom
  // continuously from whatever "fit" is currently showing).
  /** @param {HTMLImageElement|HTMLVideoElement} elem */
  function shownScale(elem) {
    const nat = naturalSize(elem);
    if (!nat.w) return zoomFactor;
    return elem.getBoundingClientRect().width / nat.w;
  }

  /** @param {number} mult */
  function zoomBy(mult) {
    if (!zoomTarget) return;
    if (zoomMode === 'fit') zoomFactor = shownScale(zoomTarget) || 1;
    zoomMode = 'manual';
    zoomFactor = Math.min(zoomMax, Math.max(zoomMin, zoomFactor * mult));
    applyZoom();
  }

  function zoomFit() {
    if (!zoomTarget) return;
    zoomMode = 'fit';
    applyZoom();
  }

  function zoomReset() {
    if (!zoomTarget) return;
    zoomMode = 'manual';
    zoomFactor = 1;
    applyZoom();
  }

  // The currently mounted <audio>/<video>, kept so it can be torn down when
  // the view changes. A detached media element keeps its decode/network
  // pipeline alive until GC; without an explicit teardown the old stream goes
  // on buffering (in a device-less environment the decoder queue grows
  // unbounded — gigabytes of RAM, then a crash). pause + drop src + load()
  // releases it immediately.
  /** @type {HTMLMediaElement|null} */
  let activeMedia = null;
  // The media file shown as a poster, waiting for playback to be asked for
  // before its element is built (see `renderMedia`), or null when none is (or
  // when it has already been mounted).
  /** @type {{kind: 'audio'|'video', path: Path, url: string, generation: number}|null} */
  let pendingMedia = null;
  // Skips the mounted video ahead when its picture freezes, for a stream the
  // probe called too slow for the processor (see catch-up.js); null otherwise.
  /** @type {import('./catch-up.js').StallWatch|null} */
  let stallWatch = null;

  // --- Playback position ------------------------------------------------
  //
  // Where the user stopped watching, kept on the metarecord of the played
  // file so the next open resumes there (doc "viewer panel"). The
  // state of the video currently mounted, or null when none is (or when it
  // has no metarecord to store a position on): { media, repo, uuid, stored,
  // timer }, with `stored` mirroring the field's value so a redundant write
  // can be skipped.
  /** @type {Playback|null} */
  let playback = null;
  // A write in flight: pause/seek/interval can all fire while one is running,
  // and each write is an event-log write — never stack them.
  let saving = false;

  /** @param {number|null} seconds */
  function showResumeHint(seconds) {
    resumeHint.hidden = seconds === null;
    resumeHint.textContent = seconds === null ? '' : `↩ ${formatPosition(seconds)}`;
    resumeHint.title =
      seconds === null ? '' : `Playback resumes at ${formatPosition(seconds)} (last stop)`;
  }

  // Persist the position of `state`'s video. Reads currentTime/duration
  // synchronously, so it is safe to call from teardown (which drops the src
  // right after); the write itself finishes in the background.
  /** @param {Playback|null} state */
  async function persistPlayback(state) {
    if (!state || saving) return;
    const { media, repo, uuid } = state;
    const position = media.currentTime;
    const action = playbackAction(position, media.duration);
    if (action === 'none') return;
    if (action === 'clear' && state.stored === null) return; // nothing stored: no revision to open
    if (
      action === 'save' &&
      state.stored !== null &&
      Math.abs(position - state.stored) < MIN_DELTA
    ) {
      return; // unmoved (the resume seek itself lands here): not worth a revision
    }
    saving = true;
    try {
      if (action === 'clear') {
        state.stored = await clearPosition(daemon, repo, uuid);
      } else {
        const written = await savePosition(daemon, repo, uuid, position);
        if (written !== null) state.stored = written;
      }
    } finally {
      saving = false;
    }
  }

  // Where the video about to be shown was left off, or null when there is
  // nothing to resume (or no metarecord to have stored one). Read *before* the
  // element is built: doing it afterwards left a daemon round trip during which
  // the browser had already loaded and painted the opening frame, only for the
  // answer to jump it elsewhere — the flicker on every resumed video.
  /** @returns {Promise<number|null>} */
  async function loadResume() {
    if (localPath !== null || selected === null) return null; // no metarecord to store it on
    return loadPosition(daemon, selected.repo, selected.uuid);
  }

  // Arm position tracking on a <video> that has not been given its source yet:
  // seek to the stored position, then keep it up to date. Writes happen on
  // pause/seek/end, on teardown, and periodically while playing — never on
  // `timeupdate` (which fires several times a second, and every write is an
  // event-log write).
  /** @param {HTMLMediaElement} media @param {number|null} stored
   *  @param {boolean} [seek] false: start from the beginning (a slideshow),
   *  though the stored position is still known — and so cleared when the
   *  video is watched to its end */
  function attachPlayback(media, stored, seek = true) {
    if (localPath !== null || selected === null) return; // no metarecord to store it on
    const { uuid, repo } = selected;
    /** @type {Playback} */
    const state = { media, repo, uuid, stored, timer: null };
    playback = state;

    if (stored !== null && seek) {
      // The element has no source yet, so `loadedmetadata` is still ahead of
      // us: the seek lands the moment the duration is known, before a single
      // frame has been decoded — no opening frame is ever shown.
      media.addEventListener(
        'loadedmetadata',
        () => {
          const target = resumeTarget(stored, media.duration);
          if (target === null) return;
          media.currentTime = target;
          showResumeHint(target);
        },
        { once: true },
      );
    }

    const persist = () => void persistPlayback(state);
    media.addEventListener('pause', persist);
    media.addEventListener('seeked', () => {
      // A skip over a frozen picture is not the user moving: no revision.
      if (stallWatch?.takeOwnSeek()) return;
      persist();
    });
    media.addEventListener('ended', persist);
    // Bounds what an abruptly killed window can lose; a paused video needs no
    // periodic write (the `pause` handler already stored its position).
    state.timer = setInterval(() => {
      if (!media.paused) persist();
    }, SAVE_INTERVAL_MS);
  }

  function teardownPlayback() {
    if (!playback) return;
    if (playback.timer !== null) clearInterval(playback.timer);
    void persistPlayback(playback); // fire and forget: the write outlives the element
    playback = null;
    showResumeHint(null);
  }

  function teardownMedia() {
    teardownPlayback();
    stallWatch?.stop();
    stallWatch = null;
    pendingMedia = null;
    if (!activeMedia) return;
    try {
      activeMedia.pause();
    } catch {
      // Not all states allow pause(); ignore.
    }
    activeMedia.removeAttribute('src');
    try {
      activeMedia.load();
    } catch {
      // load() may throw on a removed element; the src is already gone.
    }
    activeMedia = null;
  }

  // The path currently shown: the local drill-in target, or the selection.
  /** @returns {Path|undefined} */
  function viewedPath() {
    if (localNode !== null) return undefined;
    return localPath ?? paths[activeIndex];
  }

  // A node is shown — its children as tiles — rather than a file.
  function showingNode() {
    return localPath === null && (localNode !== null || paths.length === 0);
  }

  /** What the panel shows, as the history records it, or null for nothing.
   *  @returns {import('./view-history.js').View|null} */
  function currentView() {
    const path = viewedPath();
    if (path !== undefined) return { kind: 'path', path };
    const node = localNode ?? selected;
    if (node === null || shownNode === null) return null;
    return { kind: 'node', node: { uuid: node.uuid, repo: node.repo }, trail: nodeTrail };
  }

  /** Back or forward one view, or forward to the newest (doc "viewer panel").
   *  @param {'back'|'forward'|'last'} direction */
  function walkHistory(direction) {
    if (holdingChanges()) return;
    const view =
      direction === 'back' ? history.back() : direction === 'forward' ? history.forward() : history.last();
    if (view === null) return;
    ({ localPath, localNode, activeIndex, nodeTrail } = restoreView(view, { paths, selected }));
    rerender();
  }

  // Whether the panel shows the selection itself: not a file or a node walked
  // to, nor a node below the selected one.
  function onSelection() {
    return localPath === null && localNode === null && nodeTrail.length === 0;
  }

  // Back to the selection (doc "viewer:open"): what the panel shows when it
  // follows it, from wherever the walk has gone. A view like another for the
  // history.
  function openSelection() {
    if (holdingChanges() || onSelection()) return;
    localPath = null;
    localNode = null;
    nodeTrail = [];
    rerender();
  }

  // Drill into a directory entry / preview a file from the listing.
  /** @param {Path} path */
  function navigateInto(path) {
    localPath = path;
    localNode = null;
    rerender();
  }

  // Up one level: out of the drill-in, or into the folder holding the followed
  // file — returning to following the selection once we reach the originally
  // selected path.
  function navigateBack() {
    if (holdingChanges()) return;
    if (showingNode()) {
      // Up the walk below the selected node; the node itself has no "up".
      if (nodeTrail.length === 0) return;
      nodeTrail = nodeTrail.slice(0, -1);
      rerender();
      return;
    }
    const target = backTarget(localPath, paths[activeIndex]);
    if (!target.move) return;
    localPath = target.path;
    rerender();
  }

  // Back, forward and up, greyed out when there is nowhere to go.
  function navButtons() {
    const canUp = showingNode()
      ? nodeTrail.length > 0
      : backTarget(localPath, paths[activeIndex]).move;
    /** @param {string} nav @param {string} glyph @param {string} title
     *  @param {boolean} enabled @param {() => void} onclick */
    const button = (nav, glyph, title, enabled, onclick) =>
      el('button', { class: 'nav', 'data-nav': nav, title, disabled: !enabled, onclick }, glyph);
    return [
      button('back', '←', 'Back (history:prev self)', history.canBack(), () => walkHistory('back')),
      button('forward', '→', 'Forward (history:next self)', history.canForward(), () =>
        walkHistory('forward'),
      ),
      button('up', '↑', 'Up one level (cursor:parent self)', canUp, navigateBack),
      button('selection', '◎', 'Back to the selection (viewer:open selection)', !onSelection(), openSelection),
    ];
  }

  // A view is a step of the history once it is shown: a file or a folder when
  // its render starts, a node once it is read (a metarecord in no tree is
  // none). Recorded on render, a hidden panel the selection crosses keeps only
  // what it ends up showing.
  function recordView() {
    const view = currentView();
    if (view !== null) history.visit(view);
  }

  // The path on its own line, the buttons on the one below it.
  function navLine() {
    return el('div', { class: 'nav-line' }, ...navButtons());
  }

  function renderPathBar() {
    if (showingNode()) {
      pathBar.hidden = shownNode === null;
      if (shownNode === null) return;
      pathBar.replaceChildren(
        el(
          'div',
          { class: 'path-line' },
          el('span', { class: 'node-field' }, shownNode.field),
          el('span', {}, shownNode.path),
        ),
        navLine(),
      );
      return;
    }
    pathBar.hidden = false;
    /** @type {HTMLElement} */
    let path;
    if (localPath === null && paths.length > 1) {
      // Metarecord reachable at several locations: pick which one to preview.
      const select = el(
        'select',
        {
          onchange: () => {
            if (holdingChanges()) {
              select.value = String(activeIndex);
              return;
            }
            activeIndex = Number(select.value);
            rerender();
          },
        },
        paths.map((path, index) =>
          el('option', { value: String(index), selected: index === activeIndex }, path),
        ),
      );
      path = select;
    } else {
      path = el('span', {}, viewedPath() ?? '');
    }
    pathBar.replaceChildren(el('div', { class: 'path-line' }, path), navLine());
  }

  /** @type {{audio: boolean, video: boolean, missing: string[]}|null} */
  let mediaSupportCache = null;

  async function mediaSupport() {
    if (mediaSupportCache === null) {
      try {
        const response = await fetch(`${metafolder.guiServer}/__media-support`);
        mediaSupportCache = /** @type {{audio: boolean, video: boolean, missing: string[]}} */ (
          await response.json()
        );
      } catch {
        // Undeterminable (GUI server unreachable): do not degrade silently.
        mediaSupportCache = { audio: true, video: true, missing: [] };
      }
    }
    return mediaSupportCache;
  }

  // Ask the GUI server which decoders/demuxers this specific file needs and
  // lacks (runs gst-discoverer, which parses the file safely without building
  // the full decode pipeline), and whether the decoder it would pick is too
  // slow for the stream. Returns null when the probe is unreachable.
  /**
   * @param {Path} path
   * @returns {Promise<{missing: string[], slow: string|null}|null>}
   */
  async function probeFile(path) {
    try {
      const auth = metafolder.sessionToken
        ? `&token=${encodeURIComponent(metafolder.sessionToken)}`
        : '';
      const response = await fetch(
        `${metafolder.guiServer}/__media-probe?${pathQuery(path)}${auth}`,
      );
      if (response.ok)
        return /** @type {{missing: string[], slow: string|null}} */ (await response.json());
    } catch {
      // Unreachable: caller decides how to proceed.
    }
    return null;
  }

  // A media file is NEVER mounted on sight. Creating an <audio>/<video> makes
  // WebKit's web process build a GStreamer pipeline, and a pipeline that stalls
  // — a software decoder on a machine with no GPU, a 4K AV1 stream — takes the
  // whole window with it: no repaint, no keys, nothing to do but kill it. An
  // interactive walk that shows one file per question (the tagging scripts) hits
  // that reliably. So a preview shows the poster frame instead — rendered by
  // ffmpeg out of process and cached — and the element is built only once
  // playback is actually asked for. Same bargain as the GIF stills above.
  // Show the poster standing in for a media file: its first frame for a video,
  // the type glyph for audio (nothing to extract a frame from). Clicking it —
  // like `viewer:play-pause` — is what loads the player.
  /**
   * @param {'audio'|'video'} kind @param {Path} path @param {string} url
   * @param {number} generation
   */
  function renderMedia(kind, path, url, generation) {
    pendingMedia = { kind, path, url, generation };
    viewer.replaceChildren(
      el(
        'button',
        {
          class: 'media-poster',
          title: 'Load the player and play this file',
          onclick: () => void mountMedia(true),
        },
        thumbnail(metafolder.guiServer, path, {
          glyphClass: 'glyph',
          token: metafolder.sessionToken,
        }),
        el('span', { class: 'hint' }, POSTER_HINT + volumeSuffix()),
      ),
    );
  }

  // Build the element for the media waiting behind its poster, and start it when
  // asked. Everything the old eager path did happens here instead, once, at the
  // user's request: the decoder probe (gst-discoverer, which reports the missing
  // plugins without ever building the pipeline that crashes WebKit), the stored
  // playback position, the zoom target.
  /** @param {boolean} play @param {{resume?: boolean}} [options] `resume:
   *  false` starts from the beginning (a slideshow)
   *  @returns {Promise<HTMLMediaElement|null>} the element, or null when none
   *  was built (nothing waiting, the view moved on, the file cannot play) */
  async function mountMedia(play, { resume = true } = {}) {
    if (!pendingMedia) return null;
    const { kind, path, url, generation } = pendingMedia;
    const current = () => generation === renderGeneration;
    const support = await mediaSupport();
    if (!current()) return null;
    if (!support[kind]) {
      placeholder(
        `media preview disabled: missing GStreamer elements: ` +
          `${support.missing.join(', ')} (install gst-plugins-good)`,
      );
      return null;
    }
    placeholder('checking media support…');
    const probe = await probeFile(path);
    if (!current()) return null;
    if (probe && probe.missing.length > 0) {
      placeholder(
        `cannot play this file: missing GStreamer plugin(s): ${probe.missing.join(', ')} ` +
          `(try gst-libav / gst-plugins-bad / gst-plugins-ugly)`,
      );
      return null;
    }
    // Every decoder is present, but the one GStreamer will pick cannot keep
    // up with this stream: play it anyway (the user may only want to seek
    // through it) and say why it stutters, so a slow decoder is not mistaken
    // for a broken file — the symptom that motivated this check. Its picture
    // freezes once the decoder falls behind: the stall watch below skips it
    // ahead.
    if (probe && probe.slow) setMediaWarning(probe.slow, true);
    // Read the resume position before building the element, so that everything
    // the first frame depends on is already known when loading starts.
    const stored = kind === 'video' ? await loadResume() : null;
    if (!current()) return null; // the view moved on while we read
    // `preload="metadata"`: fetch only enough for the first frame and duration
    // — never buffer/decode the whole stream ahead of the viewer.
    const media = el(kind, { controls: true, preload: 'metadata' });
    activeMedia = media;
    pendingMedia = null; // mounted: play/pause is a transport control again
    // The probe found nothing missing, but keep a light fallback for other
    // runtime failures (a corrupt stream, an unreadable file). Where the web
    // view decodes no probe runs, and this is how a missing decoder shows: the
    // element's own reason is named when it gives one.
    media.addEventListener('error', () => {
      if (!current()) return;
      const reason = media.error?.message;
      placeholder(
        reason
          ? `cannot play this file: ${reason}`
          : 'cannot play this file (unsupported or corrupt media)',
      );
    });
    // The chosen level applies from the very first sample: set before the
    // source, so nothing is ever heard at a volume the user did not ask for.
    media.volume = volume;
    media.muted = muted;
    viewer.replaceChildren(media);
    // Only video is zoomable; audio has no visual frame. (Narrowing `kind` does
    // not narrow `media`, hence the instanceof.)
    if (media instanceof HTMLVideoElement) {
      setZoomTarget(media);
      attachPlayback(media, stored, resume);
      if (probe && probe.slow) stallWatch = watchStalls(media);
    }
    // The source goes on last, once every listener — the resume seek included —
    // is armed: nothing can load, and therefore be shown, before them.
    media.src = url;
    if (play) void media.play().catch(() => {});
    return media;
  }

  // Directory view: a thumbnail grid of the folder's entries, rendered in
  // windows of `dirPage` (more appended as the grid is scrolled) so a huge
  // folder neither freezes on open nor holds thousands of <img> at once.
  /** @param {Path} dir @param {number} generation */
  async function renderDirectory(dir, generation) {
    /** @type {Metafolder.FsEntry[]} */
    let entries;
    try {
      entries = await fs.readDir(dir);
    } catch (error) {
      placeholder(`cannot read the folder: ${messageOf(error)}`);
      return;
    }
    // The view may have changed while readDir was in flight; bail before
    // touching the viewer so a stale folder cannot overwrite the current one.
    if (generation !== renderGeneration) return;
    if (entries.length === 0) {
      placeholder('empty folder');
      return;
    }
    // Folders first, then files, each group alphabetical.
    entries.sort((a, b) => Number(b.is_dir) - Number(a.is_dir) || a.name.localeCompare(b.name));
    /** @param {Metafolder.FsEntry} entry */
    const tile = (entry) =>
      el(
        'button',
        { class: 'tile', title: entry.name, onclick: () => navigateInto(entry.path) },
        el(
          'span',
          { class: 'thumb' },
          thumbnail(metafolder.guiServer, entry.path, {
            isDir: entry.is_dir,
            glyphClass: 'glyph',
            token: metafolder.sessionToken,
          }),
        ),
        el('span', { class: 'name' }, entry.name),
      );

    let rendered = 0;
    const grid = el('div', { class: 'dir-grid' });
    const appendWindow = async () => {
      const next = Math.min(entries.length, rendered + dirPage);
      grid.append(...entries.slice(rendered, next).map(tile));
      rendered = next;
      dirFooter.textContent = pager.footerText();
    };
    const pager = createPagedList({
      loaded: () => rendered,
      total: () => entries.length,
      loadMore: appendWindow,
    });
    viewer.replaceChildren(grid);
    await appendWindow(); // first window
    dirFooter.hidden = false;
    detachDirScroll = pager.attach(grid);
  }

  /**
   * The children of the selected metarecord in a tree other than `mfr_path`,
   * as a grid like a folder's — or false when it is placed in none, so the
   * caller says there is no file. The tree is the one chosen in `path-ref`
   * when the node is in it (doc "viewer panel").
   *
   * @param {number} generation @returns {Promise<boolean>}
   */
  async function renderNode(generation) {
    const current = () => generation === renderGeneration;
    const sel = localNode ?? selected;
    if (sel === null) return false;
    const { repo } = sel;
    /** @type {string|null} */
    let field;
    /** @type {string} */
    let label;
    try {
      const metarecord = (await daemon.metarecords(repo, [sel.uuid])).get(sel.uuid);
      field = nodeFieldOf(metarecord, await workspace.get('path-ref:field'));
      if (!current()) return true;
      if (field === null) return false;
      const resolved = (await daemon.treePaths(repo, field, [sel.uuid]))[sel.uuid] ?? [];
      label = resolved.length > 0 ? pathText(resolved[0]) : (treeNameOf(metarecord, field) ?? '');
    } catch (error) {
      if (current()) placeholder(`cannot read the node: ${messageOf(error)}`);
      return true;
    }
    if (!current()) return true;
    const tree = field;
    shownNode = { field: tree, path: [label, ...nodeTrail.map((n) => n.name)].join('/') };
    recordView();
    renderPathBar();
    const parent = nodeTrail.at(-1)?.uuid ?? sel.uuid;
    /** @type {string|null} */
    let repoRoot = null;
    /** @type {string|null} */
    let nextCursor = null;
    /** @type {number|null} */
    let total = null;
    let rendered = 0;
    const grid = el('div', { class: 'dir-grid' });

    /** @param {Metafolder.Metarecord} child @param {Path|undefined} file */
    const tile = (child, file) => {
      const name = treeNameOf(child, tree) ?? child.uuid.slice(0, 8);
      return el(
        'button',
        {
          class: 'tile',
          title: name,
          onclick: () => {
            nodeTrail = [...nodeTrail, { uuid: child.uuid, name }];
            rerender();
          },
        },
        el(
          'span',
          { class: 'thumb' },
          thumbnail(metafolder.guiServer, file ?? null, {
            fileGlyph: '🏷',
            glyphClass: 'glyph',
            token: metafolder.sessionToken,
          }),
        ),
        el('span', { class: 'name' }, name),
      );
    };

    const loadPage = async () => {
      const result = await daemon.query(repo, {
        query: childrenQuery(tree, parent),
        select: '*',
        sort: [{ field: tree }],
        limit: dirPage,
        ...(nextCursor === null ? { count: true } : { cursor: nextCursor }),
      });
      // A child with a file shows its thumbnail: one read for the page.
      const files = await daemon.treePaths(repo, 'mfr_path', result.uuids);
      if (repoRoot === null && Object.values(files).some((p) => p.length > 0)) {
        repoRoot = await daemon.repoRoot(repo);
      }
      if (!current()) return;
      nextCursor = result.nextCursor;
      total ??= result.total;
      const root = repoRoot;
      grid.append(
        ...result.records.map((child) => {
          const rel = files[child.uuid]?.[0];
          return tile(child, rel === undefined || root === null ? undefined : underRoot(root, rel));
        }),
      );
      rendered += result.records.length;
      dirFooter.textContent = pager.footerText();
    };
    const pager = createPagedList({
      loaded: () => rendered,
      total: () => total,
      hasMore: () => nextCursor !== null,
      loadMore: loadPage,
    });
    try {
      await loadPage();
    } catch (error) {
      if (current()) placeholder(`cannot read the children: ${messageOf(error)}`);
      return true;
    }
    if (!current()) return true;
    if (rendered === 0) {
      placeholder('no children');
      return true;
    }
    viewer.replaceChildren(grid);
    dirFooter.hidden = false;
    detachDirScroll = pager.attach(grid);
    return true;
  }

  // Text preview. Fetches only the first `textPreviewLimit` bytes (the GUI
  // server honours the Range header — 206 Partial Content — so even a multi-GB
  // log only pulls this capped prefix into memory), then either renders it as a
  // <pre> or, when `force` is false and the bytes look binary, gives up.
  //
  // `force` distinguishes the two callers: an explicit text extension (.txt,
  // .md, …) is rendered as text unconditionally — that path also covers text
  // encodings the content sniff cannot (UTF-16 carries NULs) — whereas an
  // unknown/absent extension is only shown when `looksLikeText` accepts the
  // prefix, so `.tid`/`.cmake`/an extensionless script preview while a real
  // binary falls through to "no preview" instead of a wall of mojibake.
  //
  // We read arrayBuffer (not .text()) so the NUL sniff sees raw bytes and so
  // the decode is non-fatal: stray/latin-1 bytes become replacement chars
  // rather than throwing.
  /** @param {string} url @param {number} generation @param {boolean} force
   *  @param {Path} path @param {Stamp|null} stamp the file before this read */
  async function renderText(url, generation, force, path, stamp) {
    const current = () => generation === renderGeneration;
    try {
      const response = await fetch(url, {
        headers: { range: `bytes=0-${textPreviewLimit - 1}` },
      });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const bytes = new Uint8Array(await response.arrayBuffer());
      if (!current()) return;
      if (!force && !looksLikeText(bytes)) {
        placeholder('no preview available for this format');
        return;
      }
      const truncated = bytes.length >= textPreviewLimit;
      const preview = new TextDecoder().decode(bytes);
      const verdict = editableText(bytes, truncated);
      const editable = verdict.ok ? verdict.text : null;
      textShown = {
        path,
        preview: truncated ? `${preview}\n… (truncated preview)` : preview,
        saved: editable,
        current: editable,
        eol: verdict.ok ? verdict.eol : '\n',
        stamp,
        refusal: verdict.ok ? (stamp ? null : 'not editable: cannot read its state') : verdict.reason,
      };
      showTextFile();
    } catch (error) {
      if (current()) placeholder(`cannot load the file: ${messageOf(error)}`);
    }
  }

  // --- Editing a text file ------------------------------------------------
  //
  // (doc "Editing a text file"). The box is panel state, kept from one file to
  // the next like the zoom. The changes live in `textShown.current`, whichever
  // of the field or the read-only view shows them, so unticking loses nothing.

  /**
   * What the panel knows of the file it shows as text, or null for anything
   * else. `saved` and `current` are null when it cannot be edited (`refusal`
   * says why); `stamp` is the file as last read or written, for telling that
   * something else wrote to it.
   * @typedef {{mtime?: number, size?: number}} Stamp
   * @type {{path: Path, preview: string, saved: string|null, current: string|null,
   *         eol: '\n'|'\r\n', stamp: Stamp|null, refusal: string|null}|null}
   */
  let textShown = null;
  let editingText = false;
  let savingText = false;
  // The selection that moved while the file held unsaved changes: `undefined`
  // when it did not.
  /** @type {unknown} */
  let heldSelection;

  function textChanged() {
    return textShown !== null && textShown.current !== textShown.saved;
  }

  // Says so and answers true when something would replace unsaved changes.
  function holdingChanges() {
    if (!textChanged()) return false;
    void statusBar.message(
      `Unsaved changes in ${textShown ? pathText(textShown.path) : ''}: the panel stays on it until they are saved or reloaded.`,
      statusMessageMs,
    );
    return true;
  }

  function updateTextToolbar() {
    textToolbar.hidden = textShown === null;
    if (textShown === null) return;
    textEditBox.checked = editingText;
    textEditBox.disabled = textShown.refusal !== null;
    textSave.disabled = !textChanged();
    textNote.textContent = textShown.refusal ?? '';
  }

  // Puts the text file in the view: the field while editing, else what it holds
  // as text, the changes if there are any.
  function showTextFile() {
    if (!textShown) return;
    const shown = textShown;
    const scrollTop = viewer.firstElementChild?.scrollTop ?? 0;
    /** @type {HTMLElement} */
    let view;
    if (editingText && shown.refusal === null) {
      view = el('textarea', {
        spellcheck: false,
        'data-mf-focus': 'viewer-text',
        oninput: () => {
          shown.current = textArea().value;
          updateTextToolbar();
        },
      });
      viewer.replaceChildren(view);
      textArea().value = shown.current ?? '';
    } else {
      view = el('pre', {}, textChanged() ? (shown.current ?? '') : shown.preview);
      viewer.replaceChildren(view);
    }
    view.scrollTop = scrollTop;
    updateTextToolbar();
  }

  function textArea() {
    return /** @type {HTMLTextAreaElement} */ (viewer.querySelector('textarea'));
  }

  /** @param {boolean} on */
  function setEditingText(on) {
    if (on && textShown?.refusal) {
      void statusBar.message(`${pathText(textShown.path)}: ${textShown.refusal}`, statusMessageMs);
      updateTextToolbar();
      return;
    }
    editingText = on;
    showTextFile();
    if (on && textShown) textArea().focus();
  }

  // The selection held by the changes now gone, or the file read again.
  function afterChangesGone() {
    if (heldSelection === undefined) return false;
    const value = heldSelection;
    heldSelection = undefined;
    void update(value);
    return true;
  }

  /** @param {boolean} force write even over a change made on disk */
  async function saveText(force) {
    const shown = textShown;
    if (!shown || !textChanged() || savingText) return;
    savingText = true;
    const text = shown.current ?? '';
    try {
      if (!force) {
        const now = /** @type {Stamp} */ (await fs.stat(shown.path));
        if (now.mtime !== shown.stamp?.mtime || now.size !== shown.stamp?.size) {
          void statusBar.error(
            `${pathText(shown.path)} changed on disk since it was read: viewer:save force overwrites it, viewer:reload drops your changes.`,
          );
          return;
        }
      }
      await fs.writeText(shown.path, encodeEdited(text, shown.eol));
      shown.stamp = /** @type {Stamp} */ (await fs.stat(shown.path));
    } catch (error) {
      void statusBar.error(messageOf(error));
      return;
    } finally {
      savingText = false;
    }
    shown.saved = text;
    shown.preview = text;
    void statusBar.message(`Saved ${pathText(shown.path)}.`, statusMessageMs);
    updateTextToolbar();
    // Typed on while it was being written: those changes still hold the file.
    if (!textChanged()) afterChangesGone();
  }

  function reloadText() {
    if (!textShown) return;
    textShown.current = textShown.saved;
    if (!afterChangesGone()) rerender();
  }

  // Document preview: the pages are PNGs rendered out of process by poppler
  // (`GET /document`), because the file's own bytes must never be loaded as a
  // document in this origin — `/fsraw` carries the session token in its URL
  // (see `server/fsraw.rs` and the panel-invariants test). The page count comes
  // first, so navigation knows where the document ends.
  /** @param {Path} path @param {number} generation */
  async function renderDocument(path, generation) {
    // Where the web view decodes, no poppler runs (doc "Decoding media in the
    // web view"): PDF.js draws the pages, in a frame of opaque origin holding
    // no token, from the bytes read here; only the pictures come back.
    const how = await decoding(metafolder.guiServer);
    if (generation !== renderGeneration) return;
    if (how?.in_webview) {
      await renderDrawnDocument(path, generation);
      return;
    }
    const auth = metafolder.sessionToken
      ? `&token=${encodeURIComponent(metafolder.sessionToken)}`
      : '';
    let pages;
    try {
      const response = await fetch(
        `${metafolder.guiServer}/document/info?${pathQuery(path)}${auth}`,
      );
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      pages = Number((await response.json()).pages) || 0;
    } catch {
      pages = 0;
    }
    if (generation !== renderGeneration) return;
    if (pages < 1) {
      // No poppler installed, a file outside every loaded repository, or one
      // poppler cannot read — the same outcome for the viewer either way.
      placeholder('no preview available for this format');
      return;
    }
    const img = el('img', { onerror: () => placeholder('cannot render this page') });
    img.src = documentUrl(path, 1);
    viewer.replaceChildren(img);
    document_ = {
      path,
      page: 1,
      pages,
      img: /** @type {HTMLImageElement} */ (img),
      pdf: null,
      shown: null,
    };
    updateDocPager();
    setZoomTarget(/** @type {HTMLImageElement} */ (img));
  }

  /** @param {Path} path @param {number} generation */
  async function renderDrawnDocument(path, generation) {
    const pdf = await openPdf(metafolder.guiServer, path, metafolder.sessionToken ?? '');
    if (generation !== renderGeneration) {
      pdf?.close();
      return;
    }
    if (!pdf || pdf.pages < 1) {
      pdf?.close();
      placeholder('no preview available for this format');
      return;
    }
    const img = /** @type {HTMLImageElement} */ (el('img', {}));
    viewer.replaceChildren(img);
    document_ = { path, page: 1, pages: pdf.pages, img, pdf, shown: null };
    updateDocPager();
    setZoomTarget(img);
    await showPage(document_);
  }

  /**
   * Puts the document's current page in its image: a picture PDF.js draws, or
   * poppler's at `/document`.
   * @param {DocumentView} shown
   */
  async function showPage(shown) {
    const { pdf, page } = shown;
    if (!pdf) {
      shown.img.src = documentUrl(shown.path, page);
      return;
    }
    let picture;
    try {
      picture = await pdf.page(page, { scale: documentDpi / 72 });
    } catch {
      if (document_ === shown && shown.page === page) placeholder('cannot render this page');
      return;
    }
    // Moved on while it was drawn: another page, or another file.
    if (document_ !== shown || shown.page !== page) return;
    const url = URL.createObjectURL(picture);
    if (shown.shown) URL.revokeObjectURL(shown.shown);
    shown.shown = url;
    shown.img.src = url;
  }

  function updateDocPager() {
    docPager.hidden = document_ === null;
    if (document_) pageLabel.textContent = `${document_.page} / ${document_.pages}`;
  }

  // Moves to page `page`, clamped to the document. A no-op when no document is
  // shown, so the page commands are harmless bound in the panel at large.
  /** @param {number} page */
  function goToPage(page) {
    if (!document_) return;
    const next = Math.min(document_.pages, Math.max(1, page));
    if (next === document_.page) return;
    document_.page = next;
    void showPage(document_);
    updateDocPager();
  }

  async function renderViewer() {
    if (holdingChanges()) return;
    const generation = ++renderGeneration;
    // The path bar already names the next file: past the grace, the previous
    // one must not stay under it while this one is read.
    const loading = setTimeout(() => {
      if (generation === renderGeneration) placeholder('Loading…');
    }, LOADING_GRACE_MS);
    try {
      await drawViewer(generation);
    } finally {
      clearTimeout(loading);
    }
  }

  /** @param {number} generation */
  async function drawViewer(generation) {
    textShown = null;
    textToolbar.hidden = true;
    // Release any media from the previous view before showing the next one.
    teardownMedia();
    // Tear down any previous directory grid (scroll listener + footer); only
    // the directory branch re-enables them.
    if (detachDirScroll) {
      detachDirScroll();
      detachDirScroll = null;
    }
    dirFooter.hidden = true;
    // The previous file's playback warning does not apply to the next one.
    setMediaWarning(null);
    // Any zoomable media from the previous view is gone; the image/video
    // branches below re-arm it. The GIF checkbox only applies to the GIF
    // branch, which un-hides it.
    clearZoomTarget();
    gifAnimateWrap.hidden = true;
    closeDocument();
    updateDocPager();
    revokeStaticGif();
    const path = viewedPath();
    if (!path) {
      slideStep(generation, 'skip');
      if (await renderNode(generation)) return;
      if (generation !== renderGeneration) return;
      shownNode = null;
      renderPathBar();
      placeholder('No file selected');
      return;
    }
    shownNode = null;
    recordView();
    renderPathBar();
    // The file may be on a volume that is not plugged in. Saying "no preview
    // available" there would leave the user guessing why a file the database
    // knows about will not open (doc "Unmounted volumes in the GUI").
    const mount = await unavailableMount(path);
    if (generation !== renderGeneration) return;
    if (mount) {
      placeholder(unavailableLabel(mount));
      slideStep(generation, 'skip');
      return;
    }
    // A directory has no meaningful file preview: list its contents instead.
    /** @type {{is_dir?: boolean, kind?: string|null, mtime?: number, size?: number}|null} */
    let info = null;
    try {
      info = /** @type {{is_dir?: boolean, kind?: string|null, mtime?: number, size?: number}} */ (
        await fs.stat(path)
      );
    } catch {
      // Unreachable/removed: fall through to the file preview.
    }
    if (info?.is_dir) {
      slideStep(generation, 'skip');
      await renderDirectory(path, generation);
      return;
    }
    const extension = (pathText(path).split('.').pop() ?? '').toLowerCase();
    const url = rawUrl(path);

    // The kind is the content's. A name that lies — or says nothing — changes
    // nothing: `main.ts` is text and `clip.ts` a video, and both are right.
    const kind = info?.kind ?? null;
    // What the slideshow, when one runs, does with it once it is shown.
    const step = stepFor(kind);

    if (kind === 'image' || kind === 'gif') {
      const gif = kind === 'gif';
      gifAnimateWrap.hidden = !gif;
      const img = el('img', { onerror: () => placeholder('cannot load the file') });
      // A slideshow shows a GIF moving: it waits for one pass of it.
      if (gif && !animateGifs && !slideshowFollowed()) {
        try {
          const still = await staticFirstFrame(url);
          if (generation !== renderGeneration) {
            URL.revokeObjectURL(still);
            return;
          }
          staticGifUrl = still;
          img.src = still;
        } catch {
          img.src = url; // cannot rasterize: fall back to the animated original
        }
      } else {
        img.src = url;
      }
      viewer.replaceChildren(img);
      setZoomTarget(img);
      slideStep(generation, step, url);
    } else if (kind === 'audio' || kind === 'video') {
      renderMedia(kind, path, url, generation);
      slideStep(generation, step);
    } else if (kind === 'document') {
      slideStep(generation, step);
      await renderDocument(path, generation);
    } else if (text.has(extension)) {
      // A known text extension: render as text unconditionally.
      slideStep(generation, step);
      await renderText(url, generation, true, path, info);
    } else {
      slideStep(generation, step);
      // Neither a known kind nor a listed text extension: sniff the bytes and
      // preview it only if it looks like text (so plain-text files with an
      // unlisted extension work).
      await renderText(url, generation, false, path, info);
    }
  }

  /**
   * The offline mount point `path` sits on, or null — null as well when no
   * repository is active, or when the daemon cannot answer: an unavailable
   * volume is a nicer message, never a precondition for previewing a file.
   *
   * @param {Path} path absolute path
   */
  async function unavailableMount(path) {
    try {
      const repo = selected?.repo ?? (await workspace.get('active_repo'));
      if (typeof repo !== 'string' || repo === '') return null;
      const mounts = await fetchMounts(daemon, repo);
      if (mounts.length === 0) return null;
      // Mount points are matched by their text, as they are shown.
      return offlineMountFor(mounts, relativeTo(await daemon.repoRoot(repo), pathText(path)));
    } catch {
      return null;
    }
  }

  function rerender() {
    renderPathBar();
    void renderViewer();
  }

  // Loading the file (image/media/text fetch) waits for an actual display:
  // a hidden instance following selected_paths must not stream anything.
  /** @param {unknown} newPaths the `selected_paths` workspace variable */
  async function update(newPaths) {
    if (holdingChanges()) {
      heldSelection = newPaths;
      return;
    }
    paths = Array.isArray(newPaths)
      ? newPaths.filter((path) => typeof path === 'string' || isBytePath(path))
      : [];
    activeIndex = 0;
    localPath = null;
    localNode = null;
    nodeTrail = [];
    // Read the metarecord that goes with these paths: every panel that
    // publishes selected_paths sets selected_metarecord first (null when the
    // file is untracked), so the canonical state already holds the matching
    // one. Reading it here — rather than watching it — keeps the pair
    // together: a panel that later moves selected_metarecord alone (a ref
    // click in metarecord-detail) must not re-target the played file's
    // position onto another metarecord.
    selected = /** @type {Selected|null} */ ((await workspace.get('selected_metarecord')) ?? null);
    if (show) {
      // The selection moved: the slideshow's own step, or the user choosing a
      // file — then it goes on from that one (when it is in the list).
      const uuid = selected?.uuid ?? null;
      if (uuid !== null && uuid !== show.expected) show.list.jumpTo(uuid);
      show.expected = null;
      clearShowTimer();
    }
    const repo = await workspace.get('active_repo');
    activeRepo = typeof repo === 'string' && repo !== '' ? repo : null;
    touchRecent();
    metafolder.whenVisible(rerender);
  }

  // Record the view in the repo's recently-viewed list (GUI-side, no daemon
  // write) when the selection points at a tracked metarecord — only on an
  // actual change, so re-selecting the same file does not churn the list, and
  // only when the user chose it: a selection marked `auto`, which a panel made
  // by itself, is shown but not counted (doc "Why recently viewed is kept by
  // the GUI").
  function touchRecent() {
    if (selected?.uuid && !selected.auto && selected.uuid !== lastViewedUuid) {
      lastViewedUuid = selected.uuid;
      void metafolder.recent.touch(selected.repo, selected.uuid);
    }
  }

  // The selected metarecord moved alone — a reference followed in
  // metarecord-detail, or a list going from one tag to another, whose paths
  // stay empty. A file shown is kept (doc "Workspace variables"); with no file,
  // the node shown follows the selection.
  /** @param {unknown} value the `selected_metarecord` workspace variable */
  function followNode(value) {
    const next = /** @type {Selected|null} */ (value ?? null);
    // The metarecord shown, chosen again by the user after a panel had
    // selected it by itself: nothing to re-target, but now a view.
    if (selected?.auto && next && !next.auto && next.uuid === selected.uuid && next.repo === selected.repo) {
      selected = next;
      touchRecent();
      return;
    }
    if (paths.length > 0 || localPath !== null || localNode !== null || holdingChanges()) return;
    // A slideshow moves to a file, its paths written next: showing the
    // metarecord meanwhile would tell it to skip what has no file.
    if (show) return;
    selected =/** @type {Selected|null} */ (value ?? null);
    nodeTrail = [];
    touchRecent();
    metafolder.whenVisible(rerender);
  }

  // Zoom commands (also reachable from the command input / a keybinding) and
  // their toolbar buttons. The handlers no-op unless an image/video is shown.

  // Document paging. Like the zoom commands, each is a no-op unless a document
  // is being previewed.

  // --- Playback controls -------------------------------------------------
  //
  // Transport commands for the mounted <audio>/<video>
  // (doc "Media preview"): what a media player's keyboard does, reachable from the command
  // input and the keybindings. They are no-ops when the preview holds no media
  // (an image, a text file, a directory listing), so a key bound in this panel
  // is always harmless.

  /** @param {(media: HTMLMediaElement) => void} fn */
  function withMedia(fn) {
    if (activeMedia) fn(activeMedia);
  }

  void commands.register('viewer:play-pause', {
    label: 'Viewer: play / pause the media, or the animation of a GIF',
    handler: async () => {
      // A slideshow waiting (an image on screen, the pause after a video):
      // hold it, or let it go on.
      if (show && (show.timer !== null || show.paused)) {
        toggleShowPause();
        return;
      }
      // A GIF has no player: play/pause is its animation, the space key the
      // same toggle as the checkbox.
      if (!gifAnimateWrap.hidden) {
        setAnimateGifs(!animateGifs);
        return;
      }
      // Nothing mounted yet: the poster is showing, so this is the gesture that
      // loads the player rather than a transport control.
      if (pendingMedia) {
        await mountMedia(true);
        return;
      }
      withMedia((media) => {
        // play() rejects when the browser refuses to start (autoplay policy, a
        // decode failure): the media element reports that on its own.
        if (media.paused) void media.play().catch(() => {});
        else media.pause();
      });
    },
  });

  /** @param {number} delta seconds, negative to go back */
  function seekBy(delta) {
    withMedia((media) => {
      const target = seekTarget(media.currentTime, delta, media.duration);
      if (target !== null) media.currentTime = target;
    });
  }
  void commands.register('viewer:restart', {
    label: 'File: play the media from the start',
    handler: () => withMedia((media) => (media.currentTime = 0)),
  });

  /** @param {number} rate */
  function applySpeed(rate) {
    withMedia((media) => {
      media.playbackRate = rate;
      void statusBar.message(`Playback speed ${rate}×`, statusMessageMs);
    });
  }
  // ── Generic transport / view commands ───────────────────────────────────
  //
  // One command per family, the variant as its first argument, so a keybinding
  // names what it does (`viewer:zoom in`) and a user can bind a step the shipped
  // defaults never offered (`viewer:seek +5`).

  /** @type {Record<string, () => unknown>} */
  const ZOOMS = {
    in: () => zoomBy(zoomStep),
    out: () => zoomBy(1 / zoomStep),
    fit: () => zoomFit(),
    reset: () => zoomReset(),
  };
  /** @type {Record<string, () => unknown>} */
  const PAGES = {
    next: () => goToPage((document_?.page ?? 1) + 1),
    prev: () => goToPage((document_?.page ?? 1) - 1),
    first: () => goToPage(1),
    last: () => goToPage(document_?.pages ?? 1),
  };
  /** @type {Record<string, () => unknown>} */
  const SPEEDS = {
    up: () => withMedia((media) => applySpeed(nextSpeed(media.playbackRate, 1))),
    down: () => withMedia((media) => applySpeed(nextSpeed(media.playbackRate, -1))),
    reset: () => applySpeed(1),
  };
  /** @type {Record<string, () => unknown>} */
  const VOLUMES = {
    up: () => changeVolume(VOLUME_STEP),
    down: () => changeVolume(-VOLUME_STEP),
  };

  /** Builds the registration options for a one-of-these command. It returns
   *  the options rather than registering, so every command name stays a
   *  literal at its `commands.register` call — which is what a grep, and the
   *  test that checks no keybinding names a dead command, rely on.
   *  @param {string} noun @param {Record<string, () => unknown>} table
   *  @param {string} label */
  function variant(noun, table, label) {
    const names = Object.keys(table);
    return {
      label: `${label} (${names.join(' / ')})`,
      args: [
        {
          name: noun,
          prompt: () => `Which? (${names.join(' / ')})`,
          complete: () => names,
        },
      ],
      /** @param {MetafolderApi} _mf @param {string} which */
      handler: (_mf, which) => {
        const run = table[which];
        if (!run)
          throw new Error(`unknown ${noun}: "${which ?? ''}" (expected ${names.join(' / ')})`);
        return run();
      },
    };
  }

  void commands.register('viewer:zoom', variant('zoom', ZOOMS, 'File: zoom the previewed image/video'));
  void commands.register('viewer:page', variant('page', PAGES, 'File: go to a page of the document'));
  void commands.register('viewer:speed', variant('speed', SPEEDS, 'File: step the playback rate'));
  void commands.register('viewer:volume', variant('volume', VOLUMES, 'File: step the volume'));
  void commands.register('viewer:toggle-gif-animation', {
    label: 'File: play or stop the animation of a GIF',
    handler: () => setAnimateGifs(!animateGifs),
  });

  void commands.register('viewer:seek', {
    label: `File: seek the previewed media by a signed number of seconds (e.g. +${SEEK_STEP}, -${SEEK_STEP_LONG})`,
    args: [
      {
        name: 'seconds',
        prompt: () => 'Seek by how many seconds? (signed, e.g. +10 or -60)',
        complete: () => [`+${SEEK_STEP}`, `-${SEEK_STEP}`, `+${SEEK_STEP_LONG}`, `-${SEEK_STEP_LONG}`],
      },
    ],
    handler: (_mf, raw) => {
      const seconds = Number(raw);
      if (!Number.isFinite(seconds)) throw new Error(`not a number of seconds: "${raw ?? ''}"`);
      return seekBy(seconds);
    },
  });

  // Up one level is the shell's `cursor:parent` (doc "Generic panel commands"),
  // back and forward its `history:prev self` / `history:next self` (doc "Input
  // history"): the panel's history, on its root as a search history is.
  metafolder.provide({ parent: navigateBack });
  /** @type {any} */ (root).mfPanelHistory = {
    prev: async () => walkHistory('back'),
    next: async () => walkHistory('forward'),
    last: async () => walkHistory('last'),
  };

  void commands.register('viewer:open', {
    label: 'File: back to the selection, from a file, folder or node walked to',
    args: [{ name: 'what', prompt: () => 'Open what? (selection)', complete: () => ['selection'] }],
    handler: (_mf, what) => {
      if (what !== 'selection') throw new Error(`viewer:open opens the selection, not "${what ?? ''}"`);
      openSelection();
    },
  });

  /** Push the panel's level onto whatever is showing: the mounted element, or
   *  the poster's hint (which is how a pre-playback setting is visible at all). */
  function applyVolume() {
    if (activeMedia) {
      activeMedia.volume = volume;
      activeMedia.muted = muted;
    }
    const hint = viewer.querySelector('.media-poster .hint');
    if (hint) hint.textContent = POSTER_HINT + volumeSuffix();
  }

  /** What the poster adds about the volume — nothing at all when it is the
   *  plain, unmuted 100 % nobody needs telling about. */
  function volumeSuffix() {
    if (muted) return ' \u2014 muted';
    return volume < 1 ? ` \u2014 volume ${Math.round(volume * 100)}%` : '';
  }

  /** @param {number} delta */
  function changeVolume(delta) {
    volume = nextVolume(volume, delta);
    // Nudging the volume up is the natural way to undo a mute.
    if (delta > 0) muted = false;
    applyVolume();
    void statusBar.message(
      `Volume ${Math.round(volume * 100)}%${muted ? ' (muted)' : ''}`,
      statusMessageMs,
    );
  }
  void commands.register('viewer:toggle-mute', {
    label: 'File: mute / unmute',
    handler: () => {
      muted = !muted;
      applyVolume();
      void statusBar.message(
        muted ? 'Muted.' : `Unmuted (volume ${Math.round(volume * 100)}%).`,
        statusMessageMs,
      );
    },
  });

  void commands.register('viewer:toggle-edit', {
    label: 'Viewer: edit the text file shown in the panel, or stop editing it',
    handler: () => setEditingText(!editingText),
  });
  void commands.register('viewer:focus', {
    label: 'Viewer: give the keyboard to the text being edited, editing it if it was not',
    args: [{ name: 'zone', prompt: () => 'Which zone? (text)', complete: () => ['text'] }],
    handler: (_mf, /** @type {string} */ zone) => {
      if (zone !== 'text') throw new Error(`unknown zone: "${zone ?? ''}" (expected text)`);
      if (!textShown) return;
      if (editingText && viewer.querySelector('textarea')) textArea().focus();
      else setEditingText(true);
    },
  });
  void commands.register('viewer:save', {
    label: 'Viewer: write the changes to the text file [force: even over a change made on disk]',
    args: [
      {
        name: 'force',
        optional: true,
        prompt: () => 'Overwrite a change made on disk? (force)',
        complete: () => ['force'],
      },
    ],
    handler: (_mf, /** @type {string|undefined} */ force) => {
      if (force !== undefined && force !== 'force')
        throw new Error(`unknown option: "${force}" (expected force)`);
      return saveText(force === 'force');
    },
  });
  void commands.register('viewer:reload', {
    label: 'Viewer: read the text file again, dropping the changes',
    handler: reloadText,
  });
  textEditBox.addEventListener('change', () => setEditingText(textEditBox.checked));
  textSave.addEventListener('click', () => void saveText(false));
  textReload.addEventListener('click', reloadText);

  /** @param {boolean} on */
  function setAnimateGifs(on) {
    animateGifs = on;
    gifAnimateBox.checked = on;
    void renderViewer();
  }
  gifAnimateBox.addEventListener('change', () => setAnimateGifs(gifAnimateBox.checked));

  // --- Slideshow ----------------------------------------------------------
  //
  // `viewer:play` (doc "Slideshow"): one file after another, taken from the
  // checked selection or the query the metarecord list shows. It moves the
  // workspace's selection — every panel follows, this one included — and each
  // file, once shown, says what comes next (`slideStep`): an audio or a video
  // plays to its end, then a short pause; an image stays a few seconds; a GIF
  // one pass of its animation; anything else is passed over.

  /**
   * @typedef {{
   *   repo: string,
   *   list: ReturnType<typeof createPlaylist>,
   *   expected: string|null,
   *   skipped: number,
   *   timer: ReturnType<typeof setTimeout>|null,
   *   deadline: number,
   *   remaining: number|null,
   *   then: (() => unknown)|null,
   *   paused: boolean,
   * }} Show
   * `expected`: the uuid the slideshow itself selected last, to tell its own
   * steps from the user's. `skipped`: files passed over in a row — a whole
   * list of them ends the slideshow rather than spinning on a loop.
   */
  /** @type {Show|null} */
  let show = null;

  /** Whether the file shown is the slideshow's (not a drill-in of the user's). */
  function slideshowFollowed() {
    return show !== null && localPath === null && localNode === null;
  }

  function clearShowTimer() {
    if (!show) return;
    if (show.timer !== null) clearTimeout(show.timer);
    show.timer = null;
    show.remaining = null;
    show.then = null;
  }

  /** Runs `then` in `ms`, unless the slideshow is paused: then it waits for
   *  the resume. @param {number} ms @param {() => unknown} then */
  function showAfter(ms, then) {
    const s = show;
    if (!s) return;
    clearShowTimer();
    s.then = then;
    if (s.paused) {
      s.remaining = ms;
      return;
    }
    s.deadline = Date.now() + ms;
    s.timer = setTimeout(() => {
      if (show !== s) return;
      s.timer = null;
      s.then = null;
      void then();
    }, ms);
  }

  function toggleShowPause() {
    const s = show;
    if (!s) return;
    if (s.paused) {
      s.paused = false;
      const { remaining, then } = s;
      if (then) showAfter(remaining ?? 0, then);
      void statusBar.message('Slideshow resumed.', statusMessageMs);
      return;
    }
    const then = s.then;
    const remaining = s.timer !== null ? Math.max(0, s.deadline - Date.now()) : s.remaining;
    if (s.timer !== null) clearTimeout(s.timer);
    s.timer = null;
    s.paused = true;
    s.then = then;
    s.remaining = remaining;
    void statusBar.message('Slideshow paused.', statusMessageMs);
  }

  /** @param {string|null} message */
  function stopShow(message) {
    clearShowTimer();
    show = null;
    if (message) void statusBar.message(message, statusMessageMs);
  }

  /** Counts a file passed over; true when the slideshow ended for it — every
   *  file of the list in a row, so there is nothing to play. @param {Show} s */
  function noteSkip(s) {
    s.skipped += 1;
    if (s.skipped < s.list.size) return false;
    stopShow('Slideshow: nothing to play.');
    return true;
  }

  /** The absolute paths of a metarecord's file, exact. @param {string} repo
   *  @param {string} uuid @returns {Promise<Path[]>} */
  async function filePaths(repo, uuid) {
    try {
      const relative = (await daemon.treePaths(repo, 'mfr_path', [uuid]))[uuid] ?? [];
      const rootPath = await daemon.repoRoot(repo);
      // Resolved paths are "/"-rooted, '' being the root itself.
      return relative.map((p) => underRoot(rootPath, p));
    } catch {
      return [];
    }
  }

  /** The content's kind of a file, null for a folder or what cannot be read.
   *  @param {Path} path */
  async function kindOf(path) {
    try {
      const info = /** @type {{is_dir?: boolean, kind?: string|null}} */ (await fs.stat(path));
      return info?.is_dir ? null : (info?.kind ?? null);
    } catch {
      return null;
    }
  }

  /** Selects the next file of the list the slideshow can show, passing over
   *  the others — through `mf`: the `viewer:play` run for the first file (doc
   *  "Command transactions"), the panel's own API for the next ones, which
   *  its timers select once the run is over.
   *  @param {MetafolderApi} [mf] */
  async function advance(mf = metafolder) {
    const s = show;
    if (!s) return;
    clearShowTimer();
    for (;;) {
      const uuid = s.list.next();
      if (uuid === null) {
        stopShow('Slideshow finished.');
        return;
      }
      const found = await filePaths(s.repo, uuid);
      // What would be passed over is never selected: it would flash by, and
      // count as viewed (the recent panel) without having been.
      const kind = found.length > 0 ? await kindOf(found[0]) : null;
      if (show !== s) return; // stopped, or another started, meanwhile
      if (stepFor(kind) === 'skip') {
        if (noteSkip(s)) return;
        continue;
      }
      s.expected = uuid;
      await mf.workspace.set('selected_metarecord', { uuid, repo: s.repo });
      await mf.workspace.set('selected_paths', found);
      return;
    }
  }

  /**
   * What the slideshow does with the file `renderViewer` just showed.
   * @param {number} generation the render that showed it
   * @param {'media'|'image'|'gif'|'skip'} step
   * @param {string} [url] the file's raw URL (a GIF's bytes are read for its length)
   */
  function slideStep(generation, step, url) {
    const s = show;
    if (!s || generation !== renderGeneration) return;
    clearShowTimer();
    // The user walked off the slideshow's file (into a folder of the grid, up
    // out of the file): it holds until the selection moves again.
    if (!slideshowFollowed()) return;
    if (step === 'skip') {
      if (!noteSkip(s)) showAfter(0, advance);
      return;
    }
    s.skipped = 0;
    if (step === 'image') showAfter(slideshowImageMs, advance);
    else if (step === 'gif') void waitForGif(s, generation, url ?? '');
    else void playToEnd(s, generation);
  }

  /** One pass of the GIF shown, or the fixed wait when its length cannot be
   *  read. @param {Show} s @param {number} generation @param {string} url */
  async function waitForGif(s, generation, url) {
    /** @type {number|null} */
    let duration = null;
    try {
      const response = await fetch(url);
      if (response.ok) duration = gifDurationMs(new Uint8Array(await response.arrayBuffer()));
    } catch {
      // Unreadable: the fixed wait.
    }
    if (show !== s || generation !== renderGeneration) return;
    showAfter(duration ?? slideshowGifMs, advance);
  }

  /** Plays the media shown from its start, and goes on once it has ended (or
   *  could not play). @param {Show} s @param {number} generation */
  async function playToEnd(s, generation) {
    const media = await mountMedia(true, { resume: false });
    if (show !== s || generation !== renderGeneration) return;
    const next = () => {
      if (show === s && activeMedia === media) showAfter(slideshowGapMs, advance);
    };
    if (!media) {
      // It cannot play here (a missing decoder): its message stays up for the
      // pause, then the next file.
      if (!noteSkip(s)) showAfter(slideshowGapMs, advance);
      return;
    }
    media.addEventListener('ended', next);
    media.addEventListener('error', next);
  }

  /** @param {MetafolderApi} mf the `viewer:play` run
   *  @param {{target: 'selection'|'query', shuffle: boolean, loop: boolean}} request */
  async function startShow(mf, { target, shuffle, loop }) {
    stopShow(null);
    const repo = await mf.workspace.get('active_repo');
    if (typeof repo !== 'string' || repo === '') throw new Error('no active repository');
    /** @type {string[]} */
    let uuids;
    if (target === 'selection') {
      const checked = await mf.workspace.get('selected_metarecords');
      uuids = Array.isArray(checked) ? checked.filter((u) => typeof u === 'string') : [];
      if (uuids.length === 0) {
        void statusBar.message('No metarecords are checked — nothing to play.', statusMessageMs);
        return;
      }
    } else {
      // What the metarecord list shows, in its order (both published by it).
      const query = await mf.workspace.get('metarecord-list:effective-query');
      if (!query) {
        void statusBar.message('The metarecord list shows no query — nothing to play.', statusMessageMs);
        return;
      }
      const sort = await mf.workspace.get('metarecord-list:sort');
      const result = await daemon.call('POST', `/repos/${repo}/query`, {
        query,
        ...(Array.isArray(sort) && sort.length > 0 && { sort }),
      });
      uuids = Array.isArray(result) ? result.filter((u) => typeof u === 'string') : [];
      if (uuids.length === 0) {
        void statusBar.message('No metarecords match — nothing to play.', statusMessageMs);
        return;
      }
    }
    show = {
      repo,
      list: createPlaylist(uuids, { shuffle, loop }),
      expected: null,
      skipped: 0,
      timer: null,
      deadline: 0,
      remaining: null,
      then: null,
      paused: false,
    };
    const how = [shuffle && 'shuffled', loop && 'looping'].filter(Boolean).join(', ');
    void statusBar.message(
      `Slideshow: ${uuids.length} metarecord${uuids.length === 1 ? '' : 's'}${how ? ` (${how})` : ''}.`,
      statusMessageMs,
    );
    await advance(mf);
  }

  /** The option slots of `viewer:play`: either option, in either. */
  const playOption = {
    name: 'option',
    optional: true,
    prompt: () => `Option? (${PLAY_OPTIONS.join(' / ')})`,
    complete: () => PLAY_OPTIONS,
    /** @param {string[]} prior */
    when: (prior) => prior[0] !== 'stop',
  };
  void commands.register('viewer:play', {
    label: 'File: play one file after another — the checked selection or the query shown (selection / query / stop) [shuffle] [loop]',
    args: [
      {
        name: 'target',
        prompt: () => 'Play what? (selection / query / stop)',
        complete: () => ['selection', 'query', 'stop'],
      },
      playOption,
      playOption,
    ],
    /** @param {MetafolderApi} mf @param {...(string|undefined)} args */
    handler: (mf, ...args) => {
      const request = parsePlayArgs(args);
      const { target, shuffle, loop } = request;
      if (target !== 'stop') return startShow(mf, { target, shuffle, loop });
      if (show) stopShow('Slideshow stopped.');
      else void statusBar.message('No slideshow is running.', statusMessageMs);
      return undefined;
    },
  });

  // Keybindings for this panel live in keybindings.toml (when = "viewer").

  // Right-click the preview to cut/copy/paste/rename/trash the shown
  // file (shared with the file manager — see /__file-actions.js). The *shown*
  // one: after a drill-in or a step back that is not the selected path, and a
  // menu aimed at the selection would act on something that is not on screen.
  metafolder.contextMenu.addDefaultItems(() => {
    // An untracked file has the same actions: they work on the path, and only
    // need a repository for its trash.
    const repo = selected?.repo ?? activeRepo;
    const path = viewedPath();
    if (!repo || path === undefined || pathText(path) === '') return [];
    return fileMenuItems({
      metafolder,
      repo,
      path,
      onChanged: () => void workspace.set('metarecords:dirty', Date.now()),
    });
  });

  byId(root, 'zoom-in').addEventListener('click', () => zoomBy(zoomStep));
  byId(root, 'zoom-out').addEventListener('click', () => zoomBy(1 / zoomStep));
  byId(root, 'zoom-fit').addEventListener('click', zoomFit);
  byId(root, 'zoom-reset').addEventListener('click', zoomReset);
  byId(root, 'page-prev').addEventListener('click', () => goToPage((document_?.page ?? 1) - 1));
  byId(root, 'page-next').addEventListener('click', () => goToPage((document_?.page ?? 1) + 1));

  // Read again on `view:refresh` (doc "Generic panel commands"): the file as it
  // is on disk now, or the folder's listing. A medium goes back behind its
  // poster, its position kept for the next play — as when the selection moves.
  // The shell asks before losing them (doc "Edits in progress").
  metafolder.provide({
    unsaved: () => (textChanged() && textShown ? pathText(textShown.path) : null),
    discard: () => {
      if (textShown) textShown.current = textShown.saved;
      showTextFile();
    },
  });
  // Changes in the text field are only dropped once the user agrees, as for an
  // edit in the detail panel.
  metafolder.provide({
    refresh: () => {
      if (textChanged()) {
        if (!confirm(`Drop the unsaved changes in ${textShown ? pathText(textShown.path) : ''}?`)) return;
        reloadText();
        return;
      }
      metafolder.whenVisible(rerender);
    },
  });
  // The file shown, for the `file:` commands and the clipboard (doc "File
  // commands"): the workspace's selection, which this panel follows.
  metafolder.provide({
    paths: (mf) => selectedPathsOf(mf),
    // A paste lands in the folder holding the file shown.
    pasteTarget: async (mf) => {
      const path = (await selectedPathsOf(mf))[0];
      return path === undefined ? null : parentDir(path);
    },
  });

  // A change told while the first read is under way is newer than its answer.
  let toldOfChange = false;
  workspace.onChange('selected_paths', (value) => {
    toldOfChange = true;
    void update(value);
  });
  workspace.onChange('selected_metarecord', followNode);
  // The tree path-ref explores is the one a node is shown in, when it is there.
  workspace.onChange('path-ref:field', () => {
    if (paths.length > 0 || localPath !== null || localNode !== null) return;
    nodeTrail = [];
    metafolder.whenVisible(rerender);
  });
  const initialPaths = await workspace.get('selected_paths');
  if (!toldOfChange) await update(initialPaths);

  // Release the media pipeline if the panel is unmounted (workspace closed or
  // panel type switched) so it cannot keep decoding in the background.
  return () => {
    delete (/** @type {any} */ (root).mfPanelHistory);
    stopShow(null);
    teardownMedia();
    revokeStaticGif();
    if (detachDirScroll) detachDirScroll();
  };
}

/** The message of a thrown error (the fs/daemon seams throw Error). */

/** The workspace's selected paths, as the `paths` a panel provides — exact.
 *  @param {MetafolderApi} mf @returns {Promise<Path[]>} */
async function selectedPathsOf(mf) {
  const value = await mf.workspace.get('selected_paths');
  return Array.isArray(value)
    ? value.filter((path) => typeof path === 'string' || isBytePath(path))
    : [];
}

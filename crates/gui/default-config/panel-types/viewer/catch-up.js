// Skipping ahead when a video's picture freezes (doc "Why a stream the
// processor decodes warns as slow").
//
// A decoder slower than the stream falls behind the clock; GStreamer then drops
// every late frame *after* decoding it, so the decoder never catches up and the
// picture stays on one image for seconds while the sound goes on. Seeking
// flushes the pipeline and playback resumes from the new position — Firefox does
// the same when video stays late ("skip to next key frame"). Measured on the
// 4K60 AV1 stream that motivated it: about 1 image a second without, 6 to 10
// with.

// No new frame for this long, while playing, is a freeze. 300 ms skipped so
// often that the seeks themselves became the stutter.
export const STALL_MS = 500;
// How far a skip goes. `fastSeek` is what unblocks the pipeline, not the
// distance: a short one loses as little as possible.
export const SKIP_SECONDS = 0.5;
// How often the watcher looks.
const CHECK_MS = 100;
// HTMLMediaElement.HAVE_FUTURE_DATA: below it the element is waiting for data,
// which no seek fixes.
const HAVE_FUTURE_DATA = 3;

/**
 * Whether a video in this state is frozen and should be skipped ahead.
 * @param {{sinceFrameMs: number, paused: boolean, seeking: boolean,
 *   ended: boolean, readyState: number, visible: boolean, remaining: number}} state
 *   `sinceFrameMs` since the last frame shown (or since the watch, or the last
 *   seek, began); `visible`: a hidden video paints no frame, so its silence
 *   says nothing; `remaining` seconds to the end
 * @returns {boolean}
 */
export function shouldSkip(state) {
  if (state.paused || state.seeking || state.ended) return false;
  if (state.readyState < HAVE_FUTURE_DATA || !state.visible) return false;
  if (state.remaining <= SKIP_SECONDS) return false;
  return state.sinceFrameMs > STALL_MS;
}

/**
 * @typedef {object} StallWatch
 * @property {() => void} stop
 * @property {() => boolean} takeOwnSeek true once for each seek the watch made,
 *   so a `seeked` listener can tell it from the user's
 */

/**
 * Watch `video` and skip it ahead whenever its picture freezes. A web view
 * without frame callbacks cannot tell a freeze, and is left alone.
 * @param {HTMLVideoElement} video
 * @returns {StallWatch}
 */
export function watchStalls(video) {
  if (typeof video.requestVideoFrameCallback !== 'function') {
    return { stop: () => {}, takeOwnSeek: () => false };
  }
  let lastFrame = performance.now();
  let ownSeeks = 0;
  /** @type {number} */
  let callback;
  const onFrame = () => {
    lastFrame = performance.now();
    callback = video.requestVideoFrameCallback(onFrame);
  };
  callback = video.requestVideoFrameCallback(onFrame);
  // A seek, the watch's or the user's, starts the count again: the pipeline
  // needs a moment to show its first frame.
  const restart = () => {
    lastFrame = performance.now();
  };
  video.addEventListener('seeked', restart);
  video.addEventListener('playing', restart);
  const timer = setInterval(() => {
    const state = {
      sinceFrameMs: performance.now() - lastFrame,
      paused: video.paused,
      seeking: video.seeking,
      ended: video.ended,
      readyState: video.readyState,
      // Out of sight — a hidden panel (display: none), a minimised window —
      // nothing is painted, and a silence says nothing.
      visible:
        video.isConnected &&
        document.visibilityState !== 'hidden' &&
        video.getClientRects().length > 0,
      remaining: video.duration - video.currentTime,
    };
    // Back in sight, the first frame is still to come: count from now.
    if (!state.visible) restart();
    if (!shouldSkip(state)) return;
    ownSeeks += 1;
    restart();
    const target = video.currentTime + SKIP_SECONDS;
    if (typeof video.fastSeek === 'function') video.fastSeek(target);
    else video.currentTime = target;
  }, CHECK_MS);
  return {
    stop() {
      clearInterval(timer);
      video.cancelVideoFrameCallback(callback);
      video.removeEventListener('seeked', restart);
      video.removeEventListener('playing', restart);
    },
    takeOwnSeek() {
      if (ownSeeks === 0) return false;
      ownSeeks -= 1;
      return true;
    },
  };
}

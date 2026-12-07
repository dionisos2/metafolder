// The viewer panel skips ahead when a video's picture freezes (doc "Why a
// stream the processor decodes warns as slow"): a decoder slower than the
// stream falls behind, GStreamer drops every late frame after decoding it, and
// the picture stays on one image for seconds while the sound goes on. A seek
// flushes the pipeline and playback resumes — what Firefox does when video
// stays late ("skip to next key frame").

import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';
import {
  STALL_MS,
  SKIP_SECONDS,
  shouldSkip,
  watchStalls,
} from '../../default-config/panel-types/viewer/catch-up.js';

const playing = {
  sinceFrameMs: STALL_MS + 1,
  paused: false,
  seeking: false,
  ended: false,
  readyState: 4,
  visible: true,
  remaining: 60,
};

describe('shouldSkip', () => {
  test('a playing video with no new frame for longer than the budget skips', () => {
    expect(shouldSkip(playing)).toBe(true);
  });

  test('a frame shown within the budget is not a freeze', () => {
    expect(shouldSkip({ ...playing, sinceFrameMs: STALL_MS - 1 })).toBe(false);
  });

  test('nothing is expected to move while paused, seeking or ended', () => {
    expect(shouldSkip({ ...playing, paused: true })).toBe(false);
    expect(shouldSkip({ ...playing, seeking: true })).toBe(false);
    expect(shouldSkip({ ...playing, ended: true })).toBe(false);
  });

  test('waiting for data is not a slow decoder', () => {
    expect(shouldSkip({ ...playing, readyState: 2 })).toBe(false);
  });

  test('a hidden video paints no frame: no freeze can be told', () => {
    expect(shouldSkip({ ...playing, visible: false })).toBe(false);
  });

  test('never skips past the end', () => {
    expect(shouldSkip({ ...playing, remaining: SKIP_SECONDS })).toBe(false);
  });
});

/** A video element's surface the watcher reads, with frames shown on demand. */
function fakeVideo() {
  const target = new EventTarget();
  let frameCallback: (() => void) | null = null;
  const video = Object.assign(target, {
    paused: false,
    seeking: false,
    ended: false,
    readyState: 4,
    currentTime: 10,
    duration: 100,
    isConnected: true,
    getClientRects: () => [{}],
    fastSeek: vi.fn((t: number) => {
      video.currentTime = t;
    }),
    requestVideoFrameCallback: (fn: () => void) => {
      frameCallback = fn;
      return 1;
    },
    cancelVideoFrameCallback: () => {
      frameCallback = null;
    },
  });
  const showFrame = () => {
    const fn = frameCallback;
    frameCallback = null;
    fn?.();
  };
  return { video, showFrame };
}

describe('watchStalls', () => {
  beforeEach(() =>
    vi.useFakeTimers({
      toFake: ['setInterval', 'clearInterval', 'setTimeout', 'clearTimeout', 'performance'],
    }),
  );
  afterEach(() => vi.useRealTimers());

  test('a frozen picture is skipped ahead, from the current position', () => {
    const { video } = fakeVideo();
    const watch = watchStalls(video as never);
    vi.advanceTimersByTime(STALL_MS + 200);
    expect(video.fastSeek).toHaveBeenCalledTimes(1);
    expect(video.fastSeek).toHaveBeenCalledWith(10 + SKIP_SECONDS);
    watch.stop();
  });

  test('frames that keep coming never trigger a skip', () => {
    const { video, showFrame } = fakeVideo();
    const watch = watchStalls(video as never);
    for (let i = 0; i < 20; i += 1) {
      vi.advanceTimersByTime(100);
      showFrame();
    }
    expect(video.fastSeek).not.toHaveBeenCalled();
    watch.stop();
  });

  test('after a skip, it waits for the seek to land before judging again', () => {
    const { video } = fakeVideo();
    const watch = watchStalls(video as never);
    vi.advanceTimersByTime(STALL_MS + 200);
    video.seeking = true;
    vi.advanceTimersByTime(5 * STALL_MS);
    expect(video.fastSeek).toHaveBeenCalledTimes(1);
    video.seeking = false;
    video.dispatchEvent(new Event('seeked'));
    vi.advanceTimersByTime(STALL_MS - 100);
    expect(video.fastSeek).toHaveBeenCalledTimes(1);
    watch.stop();
  });

  test('the seek it made is told apart from the user’s, once', () => {
    const { video } = fakeVideo();
    const watch = watchStalls(video as never);
    expect(watch.takeOwnSeek()).toBe(false);
    vi.advanceTimersByTime(STALL_MS + 200);
    expect(watch.takeOwnSeek()).toBe(true);
    expect(watch.takeOwnSeek()).toBe(false);
    watch.stop();
  });

  test('a window out of sight paints no frame: nothing is skipped', () => {
    const { video } = fakeVideo();
    const state = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden');
    const watch = watchStalls(video as never);
    vi.advanceTimersByTime(10 * STALL_MS);
    expect(video.fastSeek).not.toHaveBeenCalled();
    watch.stop();
    state.mockRestore();
  });

  test('back in sight, the count starts again', () => {
    const { video } = fakeVideo();
    const state = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden');
    const watch = watchStalls(video as never);
    vi.advanceTimersByTime(10 * STALL_MS);
    state.mockReturnValue('visible');
    vi.advanceTimersByTime(STALL_MS - 100);
    expect(video.fastSeek).not.toHaveBeenCalled();
    watch.stop();
    state.mockRestore();
  });

  test('stopped, it no longer seeks', () => {
    const { video } = fakeVideo();
    watchStalls(video as never).stop();
    vi.advanceTimersByTime(10 * STALL_MS);
    expect(video.fastSeek).not.toHaveBeenCalled();
  });

  test('a web view without frame callbacks is left alone', () => {
    const { video } = fakeVideo();
    const bare = Object.assign(video, { requestVideoFrameCallback: undefined });
    const watch = watchStalls(bare);
    vi.advanceTimersByTime(10 * STALL_MS);
    expect(video.fastSeek).not.toHaveBeenCalled();
    expect(watch.takeOwnSeek()).toBe(false);
    watch.stop();
  });
});

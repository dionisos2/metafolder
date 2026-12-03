// repos panel: list loaded repositories, init/load new ones, open a
// repository in a workspace (doc "repos panel").

import { byId, el, messageOf, pathText, qsa } from '/__ui.js';
import { createPickRunner } from '/__value-widget.js';
import { createSelect } from '/__select.js';

/**
 * A loaded repository, as `GET /repos` lists it.
 * @typedef {{repo_uuid: string, name: string, root: string, lost?: boolean,
 *            lost_reason?: string|null,
 *            ready?: boolean, in_memory?: Residency|null}} Repo
 *
 * What of a repository's store is held in memory (doc "Holding a repository
 * in memory"), when it was loaded so.
 * @typedef {{bytes: number}} Residency
 *
 * An in-flight daemon task (doc "Tasks").
 * @typedef {{id: string, repo_uuid: string, kind: string, status: string,
 *            cancellable: boolean, phase?: string|null, done: number|null,
 *            total: number|null}} Task
 *
 * A repository the daemon's configuration names, as `GET /repos/known` lists
 * it (doc "Known repositories"); `error` when it could not be read.
 * @typedef {{name: string|null, repo_uuid: string|null, root: string|null,
 *            in_memory: boolean, startup: boolean, loaded: boolean,
 *            error: string|null}} Known
 *
 * @param {ShadowRoot} root @param {MetafolderApi} metafolder
 */
export async function mount(root, metafolder) {
  const { daemon, workspace, commands, statusBar, fs, messages } = metafolder;
  // Timing knobs (config.toml `[panels]`), with the former hard-coded fallbacks.
  const { settings } = metafolder;
  const statusErrorMs = settings.statusErrorMs;
  const taskPollMs = settings.taskPollMs;

  // Schema↔data inconsistencies are surfaced once, when a repo is opened (the
  // schema is read at repo load). Best-effort and capped: the daemon stops the
  // scan at the cap, so a repo with hundreds of thousands of violations stays
  // cheap, and we only show a heads-up — the schema takes priority either way.
  const SCHEMA_CHECK_CAP = 20;
  /** @type {Set<string>} */
  const announcedRepos = new Set();
  /** @param {string} repoUuid */
  async function announceSchemaConflicts(repoUuid) {
    if (announcedRepos.has(repoUuid)) return;
    announcedRepos.add(repoUuid);
    try {
      const res = /** @type {{violations?: unknown[], truncated?: boolean}} */ (
        await daemon.call('POST', `/repos/${repoUuid}/schema/check`, {
          limit: SCHEMA_CHECK_CAP,
        })
      );
      const n = res?.violations?.length ?? 0;
      if (n === 0) return;
      const count = res.truncated ? `${n}+` : `${n}`;
      const noun = n === 1 && !res.truncated ? 'inconsistency' : 'inconsistencies';
      void messages.append(
        `schema: ${count} ${noun} with existing data (schema takes priority; run a schema check for details)`,
      );
    } catch {
      // best-effort: a missing/!schema or transient error is not worth surfacing
    }
  }

  const list = byId(root, 'repo-list');
  const empty = byId(root, 'empty');
  const knownList = byId(root, 'known-list');
  const knownTitle = byId(root, 'known-title');
  const initForm = byId(root, 'init-form', HTMLFormElement);
  const loadForm = byId(root, 'load-form', HTMLFormElement);
  const retypeForm = byId(root, 'retype-form', HTMLFormElement);
  const retypeType = createSelect(byId(root, 'retype-type'), {
    value: 'string',
    options: [
      'string',
      'int',
      'float',
      'bool',
      'datetime',
      'ref',
      'tree_ref',
      'hierarchy_ref',
      'externalref',
      'refbase',
    ].map((t) => ({ value: t })),
  });
  /** @type {string|null} repo uuid the retype form acts on */
  let retypeTarget = null;

  // ── Folder picker ─────────────────────────────────────────────────────────
  // Reuses the value-picker system (doc "Value picker"): "Browse…" opens
  // the file-manager in the other slot and returns the chosen folder path.
  const pickRunner = createPickRunner(metafolder);
  /** @type {Metafolder.WirePath|null} cached; the default start when the input is empty */
  let homeDir = null;

  /** @param {string} path */
  function basename(path) {
    return path.split('/').filter(Boolean).pop() ?? path;
  }

  /** @param {HTMLElement} form @param {boolean} show */
  function toggleForm(form, show) {
    form.classList.toggle('hidden', !show);
    if (show) form.querySelector('input')?.focus();
  }

  async function homeDirCached() {
    if (homeDir === null) {
      try {
        homeDir = await fs.homeDir();
      } catch {
        homeDir = '/';
      }
    }
    return homeDir;
  }

  /** @param {HTMLInputElement} targetInput */
  async function browseFolder(targetInput) {
    const start = targetInput.value.trim() || (await homeDirCached());
    const path = await pickRunner.request({
      panel: 'file-manager',
      vars: { 'file-manager:dir': start },
      result: 'path',
      repo: null, // browse the raw disk: the folder is not a repo yet
      name: 'Pick a folder',
      prompt:
        'Highlight a folder (“.” = current directory) — Ctrl+Enter to confirm, Ctrl+Esc to cancel',
    });
    if (!path) return; // cancelled
    // A repository root is typed text (doc "Path representation"): the field
    // shows the path's text.
    targetInput.value = pathText(path);
    // Prefill the init name with the folder name when left blank.
    if (targetInput.id === 'init-root') {
      const nameInput = byId(root, 'init-name', HTMLInputElement);
      if (!nameInput.value.trim()) nameInput.value = basename(path);
    }
  }

  // The keyboard path to loading a repository (`repos:load`, keybindings.toml
  // "g l"): no form to fill
  // in — the folder picker opens straight away and the pick is loaded. A
  // failure has no form to land in, so it is said in the status bar.
  /** @param {MetafolderApi} mf the command's run (doc "Command transactions")
   *  @param {string} mode `on-disk` (an ordinary load) or `in-memory` */
  async function loadPicked(mf, mode) {
    if (!LOAD_MODES.includes(mode)) {
      throw new Error(`unknown mode: "${mode ?? ''}" (expected ${LOAD_MODES.join(' or ')})`);
    }
    const path = await pickRunner.request({
      panel: 'file-manager',
      vars: { 'file-manager:dir': await homeDirCached() },
      result: 'path',
      repo: null, // browse the raw disk: the folder is not a loaded repo yet
      name: 'Pick a repository',
      prompt:
        'Highlight the repository folder (\u201c.\u201d = current directory) \u2014 ' +
        'Ctrl+Enter to confirm, Ctrl+Esc to cancel',
    }, mf);
    if (!path) return; // cancelled
    try {
      const loaded = /** @type {{repo_uuid: string}} */ (
        await daemon.call('POST', '/repos/load', loadBody(path, mode === 'in-memory'))
      );
      await onCreated(mf, loadForm, loaded.repo_uuid);
    } catch (error) {
      await statusBar.error(messageOf(error), statusErrorMs);
    }
  }

  /** @type {Promise<string|null>|null} */
  let memoryRefusedOnce = null;
  /**
   * Why the daemon can hold no repository in memory on its system, or null
   * (`GET /health`, doc "Holding a repository in memory"): what greys the
   * offers. Asked once, as the system does not change; a daemon that does not
   * answer is taken to hold, and refuses by itself if it cannot.
   * @returns {Promise<string|null>}
   */
  function memoryRefused() {
    memoryRefusedOnce ??= daemon
      .call('GET', '/health')
      .then((health) => /** @type {{in_memory_refused?: string|null}} */ (health)?.in_memory_refused ?? null)
      .catch(() => null);
    return memoryRefusedOnce;
  }
  /** The last answer of {@link memoryRefused}, for the rows drawn after it.
   *  @type {string|null} */
  let refusedHere = null;

  /** How `repos:load` loads (doc "Holding a repository in memory"). */
  const LOAD_MODES = ['on-disk', 'in-memory'];

  /** @param {string} path @param {boolean} inMemory */
  function loadBody(path, inMemory) {
    return inMemory ? { root: path, in_memory: true } : { root: path };
  }

  /**
   * Where the row's repository is read: in memory, its size in the tooltip, or
   * on disk. Nothing while it loads: it is not read at all yet.
   * @param {Repo} repo @returns {HTMLElement|null}
   */
  function memoryBadge(repo) {
    const held = repo.in_memory;
    if (!held) {
      if (isLoading(repo)) return null;
      return el('span', { class: 'on-disk', title: 'read from the disk' }, 'on disk');
    }
    const size = `${Math.ceil(held.bytes / (1 << 20))} MiB`;
    return el('span', { class: 'memory', title: `a copy of ${size} in memory` }, 'in memory');
  }

  /**
   * A repository whose root went away — or taken out of service for the
   * reason it gives: no longer loaded, nothing in it can be opened, retyped
   * or watched. It says where it was and how to resume; Forget unloads it for
   * good.
   * @param {Repo} repo
   */
  function lostRow(repo) {
    return el(
      'li',
      { class: 'repo lost' },
      el(
        'div',
        { class: 'repo-head' },
        el('strong', {}, repo.name),
        el('span', { class: 'root' }, repo.root),
        el('span', { class: 'uuid' }, repo.repo_uuid.slice(0, 8)),
        el(
          'button',
          {
            class: 'repo-unload',
            type: 'button',
            title: 'Stop listing this repository',
            onclick: () => void unloadRepo(repo.repo_uuid),
          },
          'Forget',
        ),
      ),
      el(
        'div',
        { class: 'repo-lost' },
        repo.lost_reason
          ? `Taken out of service: ${repo.lost_reason}`
          : 'Its root is no longer there (moved, removed or unmounted). ' +
              'If it moved, load it where it is now: mf repo load <new root>, or Load… above.',
      ),
    );
  }

  // A repository still loading answers its data routes with 503 (doc
  // "Creating and loading a repository"): its row cannot be opened, and is
  // repainted when the load is done. One the panel loaded itself into a
  // workspace with none is adopted then, not before.
  /** @type {Set<string>} */
  let loading = new Set();
  /** @type {{mf: MetafolderApi, uuid: string}|null} */
  let pendingAdopt = null;

  /** @param {Repo} repo */
  const isLoading = (repo) => !repo.lost && repo.ready === false;

  /** The known repositories not loaded (doc "Known repositories"). */
  async function knownNotLoaded() {
    const known = /** @type {Known[]} */ ((await daemon.call('GET', '/repos/known')) ?? []);
    return known.filter((k) => !k.loaded);
  }

  /** Loads the known repository `name`, as the row's buttons and
   *  `repos:load-known` do. Without `inMemory` its entry in the configuration
   *  decides (doc "Known repositories").
   *  @param {MetafolderApi} mf @param {string} name @param {boolean} [inMemory] */
  async function loadKnown(mf, name, inMemory = false) {
    const body = inMemory ? { name, in_memory: true } : { name };
    const loaded = /** @type {{repo_uuid: string}} */ (
      await daemon.call('POST', '/repos/load', body)
    );
    await onCreated(mf, loadForm, loaded.repo_uuid);
  }

  /** @param {Known} known */
  function knownRow(known) {
    if (known.error !== null || known.name === null) {
      return el(
        'li',
        { class: 'repo known unreadable' },
        el('div', { class: 'repo-head' }, el('span', { class: 'root' }, known.root ?? '')),
        el('div', { class: 'repo-lost' }, `Cannot be read: ${known.error ?? 'no name'}`),
      );
    }
    const name = known.name;
    /** @param {boolean} inMemory */
    const load = (inMemory) =>
      void loadKnown(metafolder, name, inMemory).catch((error) =>
        statusBar.error(`cannot load ${name}: ${messageOf(error)}`, statusErrorMs),
      );
    return el(
      'li',
      { class: 'repo known' },
      el(
        'div',
        { class: 'repo-head' },
        el('strong', {}, name),
        known.in_memory ? el('span', { class: 'memory', title: 'loaded in memory' }, 'in memory') : null,
        el('span', { class: 'root' }, known.root ?? ''),
        el(
          'button',
          {
            class: 'repo-unload',
            type: 'button',
            title: 'Load this repository into the daemon',
            onclick: () => load(false),
          },
          'Load',
        ),
        // Its entry already loads it in memory: Load does just that.
        known.in_memory
          ? null
          : el(
              'button',
              {
                class: 'repo-load-memory',
                type: 'button',
                disabled: refusedHere !== null,
                title:
                  refusedHere !== null
                    ? `Cannot be held in memory here: ${refusedHere}`
                    : 'Load this repository with its store held in memory',
                onclick: () => load(true),
              },
              'Load in memory',
            ),
      ),
    );
  }

  async function refreshKnown() {
    /** @type {Known[]} */
    let known;
    try {
      known = await knownNotLoaded();
    } catch (error) {
      // An older daemon, or a config.toml it cannot read: the loaded ones are
      // still shown, and the status bar says why the known ones are not.
      known = [];
      void statusBar.error(`known repositories: ${messageOf(error)}`, statusErrorMs);
    }
    knownTitle.hidden = known.length === 0;
    knownList.replaceChildren(...known.map(knownRow));
  }

  async function refresh() {
    refusedHere = await memoryRefused();
    await refreshKnown();
    /** @type {Repo[]} */
    let repos;
    try {
      // The lost ones too: unloaded because their root went away, they are
      // listed so the user sees why they answer nothing (doc "When the root moves").
      repos = /** @type {Repo[]} */ ((await daemon.call('GET', '/repos?lost=true')) ?? []);
    } catch (error) {
      await statusBar.error(error);
      return;
    }
    loading = new Set(repos.filter(isLoading).map((r) => r.repo_uuid));
    empty.hidden = repos.length > 0;
    list.replaceChildren(
      ...repos.map((repo) =>
        repo.lost
          ? lostRow(repo)
          : el(
              'li',
              { class: isLoading(repo) ? 'repo loading' : 'repo' },
              // Only the header opens the repo; the tasks block below it carries its
              // own (stop) buttons, so it must not share the row's click target.
              el(
                'div',
                {
                  class: 'repo-head',
                  title: isLoading(repo) ? 'Still loading: it can be opened once loaded' : '',
                  onclick: () => {
                    if (loading.has(repo.repo_uuid)) {
                      void statusBar.message(`${repo.name} is still loading`, 3000);
                    } else void openRepo(repo.repo_uuid);
                  },
                },
                el('strong', {}, repo.name),
                isLoading(repo) ? el('span', { class: 'loading-badge' }, 'loading…') : null,
                memoryBadge(repo),
                el('span', { class: 'root' }, repo.root),
                el('span', { class: 'uuid' }, repo.repo_uuid.slice(0, 8)),
                el(
                  'button',
                  {
                    class: 'repo-memory',
                    type: 'button',
                    disabled: isLoading(repo) || (!repo.in_memory && refusedHere !== null),
                    title: repo.in_memory
                      ? 'Let go of the copy in memory, and read the store on disk again'
                      : refusedHere !== null
                        ? `Cannot be held in memory here: ${refusedHere}`
                        : 'Copy the store into memory, so that no read waits on the disk',
                    onclick: (/** @type {Event} */ event) => {
                      event.stopPropagation();
                      void toggleMemory(repo).catch((error) =>
                        statusBar.error(`${repo.name}: ${messageOf(error)}`, statusErrorMs),
                      );
                    },
                  },
                  repo.in_memory ? 'Read on disk' : 'Hold in memory',
                ),
                el(
                  'button',
                  {
                    class: 'repo-unload',
                    type: 'button',
                    title: 'Convert a field type across this repository',
                    onclick: (/** @type {Event} */ event) => {
                      event.stopPropagation();
                      openRetype(repo.repo_uuid, repo.name);
                    },
                  },
                  'Retype…',
                ),
                el(
                  'button',
                  {
                    class: 'repo-unload',
                    type: 'button',
                    title: 'Unload this repository from the daemon',
                    // The header row opens the repo on click; keep that from firing.
                    onclick: (/** @type {Event} */ event) => {
                      event.stopPropagation();
                      void unloadRepo(repo.repo_uuid);
                    },
                  },
                  'Unload',
                ),
              ),
              el('ul', { class: 'repo-tasks', 'data-tasks-for': repo.repo_uuid }),
              el('div', { class: 'repo-watch', 'data-watch-for': repo.repo_uuid }),
            ),
      ),
    );
    // Repaint the (now empty) task blocks right away so they don't wait a full
    // poll interval to appear.
    await pollTasks();
    await pollWatch();
    if (pendingAdopt) {
      const { mf, uuid } = pendingAdopt;
      const listed = repos.some((r) => r.repo_uuid === uuid && !r.lost);
      if (!listed) pendingAdopt = null; // unloaded meanwhile: nothing to adopt
      else if (!loading.has(uuid)) {
        pendingAdopt = null;
        await adoptOrAnnounce(mf, uuid);
      }
    }
  }

  /** Repaints the list once a repository it shows as loading is done (or gone). */
  async function pollLoading() {
    if (loading.size === 0) return;
    /** @type {Repo[]} */
    let repos;
    try {
      repos = /** @type {Repo[]} */ ((await daemon.call('GET', '/repos?lost=true')) ?? []);
    } catch {
      return;
    }
    const still = new Set(repos.filter(isLoading).map((r) => r.repo_uuid));
    if ([...loading].some((uuid) => !still.has(uuid))) await refresh();
  }

  // ── Running tasks ─────────────────────────────────────────────────────────
  // Poll the daemon for in-flight tasks (doc "Tasks") and surface the active
  // ones under their repository, each with a Stop button when the daemon says
  // the task can be stopped (`cancellable`, doc "Cancelling a task") — stopping
  // a flush pauses the repository's tracking (doc "Pausing the watcher"), which the row below then
  // offers to resume.

  async function pollTasks() {
    /** @type {Task[]} */
    let tasks;
    try {
      tasks = /** @type {Task[]} */ ((await daemon.call('GET', '/tasks')) ?? []);
    } catch {
      return; // A transient daemon hiccup: leave the last paint in place.
    }
    /** @type {Map<string, Task[]>} */
    const byRepo = new Map();
    for (const task of tasks) {
      if (task.status !== 'running' && task.status !== 'pending') continue;
      const known = byRepo.get(task.repo_uuid);
      if (known) known.push(task);
      else byRepo.set(task.repo_uuid, [task]);
    }
    for (const container of qsa(list, '.repo-tasks')) {
      const forRepo = container.dataset.tasksFor;
      if (!forRepo) continue;
      renderTasks(container, forRepo, byRepo.get(forRepo) ?? []);
    }
  }

  /** @param {HTMLElement} container @param {string} repoUuid @param {Task[]} tasks */
  function renderTasks(container, repoUuid, tasks) {
    container.replaceChildren(
      ...tasks.map((task) => {
        const progress =
          task.done !== null && task.total !== null ? ` ${task.done}/${task.total}` : '';
        const label = `${task.kind}: ${task.phase || task.status}${progress}`;
        const children = [el('span', { class: 'task-label' }, label)];
        if (task.cancellable) {
          children.push(
            el(
              'button',
              {
                class: 'task-stop',
                type: 'button',
                onclick: () => void stopTask(repoUuid, task.id, task.kind),
              },
              'Stop',
            ),
          );
        }
        return el('li', { class: 'repo-task' }, ...children);
      }),
    );
  }

  /** @param {string} repoUuid @param {string} taskId @param {string} kind */
  async function stopTask(repoUuid, taskId, kind) {
    try {
      await daemon.call('POST', `/repos/${repoUuid}/tasks/${taskId}/cancel`);
      // A stopped flush leaves the repository paused on purpose: say so, or the
      // user is left wondering why nothing is being tracked any more.
      void statusBar.message(
        kind === 'flush' ? 'flush stopped — tracking paused, nothing lost' : 'stopping task…',
        kind === 'flush' ? 6000 : 3000,
      );
    } catch (error) {
      void statusBar.message(`cannot stop task: ${messageOf(error)}`, 6000);
    }
    await pollTasks();
    await pollWatch();
  }

  // ── Tracking notices ──────────────────────────────────────────────────────
  // Three conditions leave a repository recording less than it looks like it
  // does, and each one makes it look broken if it is not said out loud: its
  // ingestion is paused, its watch budget could not cover the whole tree, or
  // the kernel is refusing watches to a daemon that has not reached its own
  // ceiling. All three live on the repository's row, next to which source
  // watches it where that is not simply the broker (doc "Watch sources and
  // regimes", doc "Uncovered mounts").

  /**
   * @typedef {{limit: number|null, share: number, cap: number|null,
   *            starved: boolean, exceeded_dirs: number}} WatchBudget
   * @typedef {{mounts: {path: string, reason: string}[], watched_dirs: number}} Uncovered
   * @typedef {{paused?: boolean, pending_events?: number|null, backend?: string,
   *            backend_reason?: string|null, uncovered?: Uncovered|null,
   *            watched_dirs?: number|null, watch_budget?: WatchBudget|null}} WatchStatus
   */

  async function pollWatch() {
    for (const container of qsa(list, '.repo-watch')) {
      const repoUuid = container.dataset.watchFor;
      if (!repoUuid) continue;
      /** @type {WatchStatus} */
      let status;
      try {
        status = /** @type {WatchStatus} */ (
          await daemon.call('GET', `/repos/${repoUuid}/watch`)
        );
      } catch {
        continue; // A transient hiccup: leave the last paint in place.
      }
      container.replaceChildren(...watchNotices(repoUuid, status));
    }
  }

  /**
   * The notices a repository's tracking state deserves, in order of how much
   * they mean: nothing at all when everything is watched and running.
   * @param {string} repoUuid
   * @param {WatchStatus|null} status
   * @returns {Element[]}
   */
  function watchNotices(repoUuid, status) {
    /** @type {Element[]} */
    const notices = [];
    if (!status) return notices;

    if (status.paused) {
      const waiting =
        typeof status.pending_events === 'number'
          ? ` — ${status.pending_events} event(s) waiting`
          : '';
      notices.push(
        el('span', { class: 'watch-paused' }, `tracking paused${waiting}`),
        el(
          'button',
          {
            class: 'watch-resume',
            type: 'button',
            title: 'Resume tracking and apply the buffered events',
            onclick: (/** @type {Event} */ event) => {
              event.stopPropagation();
              void resumeWatch(repoUuid);
            },
          },
          'Resume',
        ),
      );
    }

    // Off the broker: the whole tree is on inotify watches. Said quietly —
    // without a broker installed, that is the normal state.
    if (status.backend_reason) {
      notices.push(
        el(
          'span',
          {
            class: 'watch-fallback',
            title: `fanotify broker not used: ${status.backend_reason}`,
          },
          'watched with inotify',
        ),
      );
    }

    // Mounts beneath the root the broker cannot mark (gocryptfs, sshfs…):
    // inotify watches them, inside them only.
    const mounts = status.uncovered?.mounts ?? [];
    if (mounts.length > 0) {
      const dirs = status.uncovered?.watched_dirs ?? 0;
      notices.push(
        el(
          'span',
          {
            class: 'watch-uncovered',
            title:
              'The fanotify broker cannot cover these mounts; they are watched with ' +
              `inotify (${dirs} watch(es)):\n` +
              mounts.map((m) => `${m.path}: ${m.reason}`).join('\n'),
          },
          `inotify inside ${mounts.map((m) => m.path).join(', ')}`,
        ),
      );
    }

    const budget = status.watch_budget;
    if (!budget) return notices;

    // Someone else holds the watches. Transient and external, so the daemon
    // records nothing — which is exactly why it has to be visible for as long
    // as it lasts (doc "The watch budget").
    if (budget.starved) {
      notices.push(
        el(
          'span',
          {
            class: 'watch-starved',
            title:
              'Another program holds the inotify watches. This daemon is below its own ' +
              'ceiling, so nothing was recorded — changes in the directories it could not ' +
              'watch go unnoticed until a reconcile.',
          },
          'out of inotify watches',
        ),
      );
    }

    // Subtrees the budget could not afford. A count means little without the
    // names, so the notice opens them.
    if (budget.exceeded_dirs > 0) {
      const used = status.watched_dirs ?? 0;
      const of = budget.cap === null ? '' : ` of ${budget.cap}`;
      notices.push(
        el(
          'button',
          {
            class: 'watch-excluded',
            type: 'button',
            title:
              `${used}${of} watch(es) used (share ${budget.share}%). ` +
              'These subtrees are still tracked — reconcile walks them — but changes ' +
              'in them are not noticed live. Click to list them.',
            onclick: (/** @type {Event} */ event) => {
              event.stopPropagation();
              void showExceeded(repoUuid);
            },
          },
          `${budget.exceeded_dirs} subtree(s) unwatched`,
        ),
      );
    }
    return notices;
  }

  /**
   * Lists the subtrees left unwatched for want of budget.
   * @param {string} repoUuid
   */
  async function showExceeded(repoUuid) {
    try {
      const body = /** @type {{exceeded?: string[]}} */ (
        await daemon.call('GET', `/repos/${repoUuid}/watch/exceeded`)
      );
      const paths = body?.exceeded ?? [];
      void messages.append(
        paths.length
          ? `unwatched subtrees (watch budget): ${paths.join(', ')}`
          : 'no subtree is excluded',
      );
      void statusBar.message(`${paths.length} subtree(s) listed in the messages`, 4000);
    } catch (error) {
      void statusBar.message(`cannot list unwatched subtrees: ${messageOf(error)}`, 6000);
    }
  }

  /** @param {string} repoUuid */
  async function resumeWatch(repoUuid) {
    try {
      await daemon.call('POST', `/repos/${repoUuid}/watch/resume`);
      void statusBar.message('tracking resumed', 3000);
    } catch (error) {
      void statusBar.message(`cannot resume tracking: ${messageOf(error)}`, 6000);
    }
    await pollWatch();
  }

  /** Holds a loaded repository's store in memory, or lets go of it (doc
   *  "Holding a repository in memory"): the opposite of what `repo` says.
   *  @param {Repo} repo */
  async function toggleMemory(repo) {
    const held = /** @type {Repo} */ (
      await daemon.call('POST', `/repos/${repo.repo_uuid}/memory`, {
        in_memory: !repo.in_memory,
      })
    );
    void statusBar.message(
      held.in_memory ? `${repo.name}: held in memory` : `${repo.name}: no longer held in memory`,
      3000,
    );
    await refresh();
  }

  // Unload a repository from the daemon (doc "Repository endpoints"):
  // stops its watcher and releases its DB lock, then refreshes the list.
  /** @param {string} repoUuid */
  async function unloadRepo(repoUuid) {
    try {
      await daemon.call('POST', `/repos/${repoUuid}/unload`);
      void statusBar.message('repository unloaded', 3000);
    } catch (error) {
      void statusBar.message(`cannot unload: ${messageOf(error)}`, 6000);
    }
    await refresh();
  }

  // Selecting a repo: adopt it in place when the workspace has none yet
  // (startup case), otherwise open a new workspace.
  /** @param {string} repoUuid */
  async function openRepo(repoUuid) {
    try {
      const current = await workspace.get('active_repo');
      if (current === null) {
        await workspace.adoptRepo(repoUuid);
        await commands.invoke(['panel:open', 'here', 'metarecord-list']);
      } else {
        // A workspace's repository never changes: an empty workspace on it,
        // the list opened there (doc "Workspaces").
        const ws = await workspace.create({ repo: repoUuid });
        await metafolder.withContext({ ws, slot: metafolder.context.slot }, (mf) =>
          mf.invoke(['panel:open', 'here', 'metarecord-list']),
        );
      }
      void announceSchemaConflicts(repoUuid); // once-per-repo heads-up
    } catch (error) {
      void statusBar.error(`cannot open the repository: ${messageOf(error)}`, statusErrorMs);
    }
  }

  // Shared post-creation flow: hide the form, refresh the list, and either adopt
  // the new repo (if none is active) or announce it — through `mf`, a
  // command's run or the panel's own API for a form.
  /** @param {MetafolderApi} mf @param {HTMLElement} form @param {string} repoUuid */
  async function onCreated(mf, form, repoUuid) {
    toggleForm(form, false);
    await refresh();
    if (loading.has(repoUuid)) {
      pendingAdopt = { mf, uuid: repoUuid };
      void statusBar.message(`Repository loading: ${repoUuid.slice(0, 8)}…`, 6000);
      return;
    }
    await adoptOrAnnounce(mf, repoUuid);
  }

  /** @param {MetafolderApi} mf @param {string} repoUuid */
  async function adoptOrAnnounce(mf, repoUuid) {
    const current = await mf.workspace.get('active_repo');
    if (current === null) {
      await mf.workspace.adoptRepo(repoUuid);
      await mf.commands.invoke(['panel:open', 'here', 'metarecord-list']);
    } else {
      void statusBar.message(
        `Repository ready: ${repoUuid.slice(0, 8)}… (open it from the list)`,
        6000,
      );
    }
  }

  /**
   * @param {HTMLElement} form @param {string} path @param {unknown} payload
   * @param {HTMLElement} errorElement
   */
  async function submit(form, path, payload, errorElement) {
    errorElement.textContent = '';
    try {
      const created = /** @type {{repo_uuid: string}} */ (
        await daemon.call('POST', path, payload)
      );
      await onCreated(metafolder, form, created.repo_uuid);
    } catch (error) {
      errorElement.textContent = messageOf(error);
    }
  }

  // Repo creation goes through daemon.initRepo (core::repo_init): it also applies
  // the `default` ignore preset to the new root, which a raw POST /repos/init
  // would skip (the daemon writes no default ignores itself).
  /**
   * @param {HTMLElement} form @param {{root: string, name?: string}} opts
   * @param {HTMLElement} errorElement
   */
  async function submitInit(form, opts, errorElement) {
    errorElement.textContent = '';
    try {
      const repoUuid = await daemon.initRepo(opts);
      await onCreated(metafolder, form, repoUuid);
    } catch (error) {
      errorElement.textContent = messageOf(error);
    }
  }

  // ── Retype a field across a whole repository (doc "Changing a field's type") ────────

  /** @param {string} repoUuid @param {string} repoName */
  function openRetype(repoUuid, repoName) {
    retypeTarget = repoUuid;
    byId(root, 'retype-target').textContent = `Repository: ${repoName}`;
    byId(root, 'retype-error').textContent = '';
    byId(root, 'retype-name', HTMLInputElement).value = '';
    toggleForm(retypeForm, true);
  }

  /** @param {Event} event */
  async function onRetypeSubmit(event) {
    event.preventDefault();
    const errorElement = byId(root, 'retype-error');
    errorElement.textContent = '';
    const name = byId(root, 'retype-name', HTMLInputElement).value.trim();
    const to = retypeType.get() ?? 'string';
    if (!name || !retypeTarget) return;
    try {
      // Count the metarecords carrying the field, to describe the change.
      const count = /** @type {{total?: number|null}} */ (
        await daemon.call('POST', `/repos/${retypeTarget}/query`, {
          query: { type: 'is_present', field: name },
          select: '*',
          limit: 1,
          count: true,
        })
      );
      const n = count.total ?? 0;
      const ok = confirm(
        `Convert field "${name}" to ${to} on ${n} metarecord${n === 1 ? '' : 's'} ` +
          `across this repository?\n\nValues that cannot be converted fall back to ` +
          `the type's default (and Nothing rows are left untouched).`,
      );
      if (!ok) return;
      const resp = /** @type {{converted?: number, fallback_count?: number}} */ (
        await daemon.call('POST', `/repos/${retypeTarget}/retype`, { name, to })
      );
      toggleForm(retypeForm, false);
      const converted = resp.converted ?? 0;
      const fell = resp.fallback_count ?? 0;
      // Each lost value is traced on its metarecord, save the trace's own
      // (doc "Changing a field's type").
      const traced = name === 'retype_lost' ? '' : ', traced in retype_lost';
      void statusBar.message(
        `Retyped "${name}" to ${to}: ${converted} value(s) converted` +
          (fell > 0 ? `, ${fell} metarecord(s) lost a value that did not convert${traced}` : '') +
          '.',
        7000,
      );
      // Other panels reading this repo should refresh.
      await workspace.set('metarecords:dirty', Date.now());
    } catch (error) {
      errorElement.textContent = messageOf(error);
    }
  }
  retypeForm.addEventListener('submit', (event) => void onRetypeSubmit(event));

  initForm.addEventListener('submit', (event) => {
    event.preventDefault();
    const root_ = byId(root, 'init-root', HTMLInputElement).value.trim();
    const name = byId(root, 'init-name', HTMLInputElement).value.trim();
    const opts = name ? { root: root_, name } : { root: root_ };
    void submitInit(initForm, opts, byId(root, 'init-error'));
  });

  loadForm.addEventListener('submit', (event) => {
    event.preventDefault();
    const root_ = byId(root, 'load-root', HTMLInputElement).value.trim();
    void submit(loadForm, '/repos/load', loadBody(root_, false), byId(root, 'load-error'));
  });
  byId(root, 'load-memory').addEventListener('click', () => {
    const input = byId(root, 'load-root', HTMLInputElement);
    // The form's own validation, as its submit button would have it.
    if (!input.reportValidity()) return;
    void submit(loadForm, '/repos/load', loadBody(input.value.trim(), true), byId(root, 'load-error'));
  });

  byId(root, 'show-init').addEventListener('click', () => toggleForm(initForm, true));
  byId(root, 'show-load').addEventListener('click', () => toggleForm(loadForm, true));
  byId(root, 'refresh').addEventListener('click', () => void refresh());
  for (const button of qsa(root, '.cancel')) {
    button.addEventListener('click', () => {
      const form = button.closest('form');
      if (form) toggleForm(form, false);
    });
  }
  for (const button of qsa(root, '.browse')) {
    button.addEventListener('click', () => {
      const target = button.dataset.target;
      if (target) void browseFolder(byId(root, target, HTMLInputElement));
    });
  }

  void commands.register('repos:open-init', {
    label: 'Repos: open the init form',
    handler: () => toggleForm(initForm, true),
  });
  // The form's keyboard and script path: the same creation (the ignore preset
  // included), with the folder and the name as arguments. A refusal throws, and
  // the shell reports it like any command's failure.
  void commands.register('repos:init', {
    label: 'Repos: create a repository in a folder (name optional, default: the folder name)',
    args: [
      { name: 'root', prompt: () => 'Create a repository in which folder?' },
      { name: 'name', optional: true, prompt: () => 'Name (empty: the folder name):' },
    ],
    handler: async (mf, root_, name) => {
      const trimmed = (name ?? '').trim();
      const opts = trimmed ? { root: root_.trim(), name: trimmed } : { root: root_.trim() };
      await onCreated(mf, initForm, await mf.daemon.initRepo(opts));
    },
  });
  void commands.register('repos:load-known', {
    label: "Repos: load a repository the daemon's configuration knows, by its name [in-memory]",
    args: [
      {
        name: 'repo',
        prompt: () => 'Load which known repository?',
        complete: async () =>
          (await knownNotLoaded()).flatMap((k) => (k.name === null ? [] : [k.name])),
      },
      {
        name: 'memory',
        optional: true,
        prompt: () => 'Hold it in memory? (in-memory)',
        complete: () => ['in-memory'],
      },
    ],
    handler: (mf, name, memory) => {
      if (memory !== undefined && memory !== 'in-memory') {
        throw new Error(`unknown mode: "${memory}" (expected in-memory)`);
      }
      return loadKnown(mf, name.trim(), memory === 'in-memory');
    },
  });
  void commands.register('repos:load', {
    label: 'Repos: pick a folder and load the repository in it (on-disk, or in-memory: held in memory)',
    args: [
      {
        name: 'mode',
        prompt: () => 'Load it on disk, or hold it in memory?',
        complete: () => LOAD_MODES,
      },
    ],
    handler: loadPicked,
  });
  // Read again on `view:refresh` (doc "Generic panel commands").
  metafolder.provide({ refresh: () => refresh() });
  void commands.register('repos:open-retype', {
    label: 'Repos: open the field-type conversion form for the active repository',
    reveal: true,
    handler: async () => {
      // Says so and stops rather than throwing: this one opens a form, and a
      // form that cannot be filled in is not an error to report.
      const found = await activeRepoOrNull();
      if (!found) {
        void statusBar.message('no active repository', 4000);
        return;
      }
      openRetype(found.uuid, found.name);
    },
  });

  // The four commands below are the panel's buttons, made reachable the way
  // every other behaviour is (doc "Commands"):
  // Unload, a task's Stop, Resume tracking, and the unwatched-subtree
  // notice. They were clickable and nothing else — invisible to the autocomplete,
  // unbindable, and unreachable from a script.

  void commands.register('repos:unload', {
    label: 'Repos: unload a repository from the daemon',
    args: [
      {
        name: 'repo',
        prompt: () => 'Unload which repository?',
        complete: async () => (await loadedRepos()).map((r) => r.name),
      },
    ],
    handler: async (_mf, name) => {
      const repos = await loadedRepos();
      const repo = repos.find((r) => r.name === name.trim());
      if (!repo) throw new Error(`no loaded repository named "${name}"`);
      await unloadRepo(repo.repo_uuid);
    },
  });

  // Holds a loaded repository's store in memory, or lets go of it, without
  // unloading it (doc "Holding a repository in memory").
  void commands.register('repos:toggle-memory', {
    label: 'Repos: hold a repository in memory, or let go of it (default: the active one)',
    args: [
      {
        name: 'repo',
        optional: true,
        prompt: () => 'Which repository? (empty: the active one)',
        complete: async () => (await loadedRepos()).map((r) => r.name),
      },
    ],
    handler: async (_mf, name) => {
      const repos = await loadedRepos();
      const wanted = (name ?? '').trim();
      const uuid = wanted ? null : (await activeRepo()).uuid;
      const repo = repos.find((r) => (wanted ? r.name === wanted : r.repo_uuid === uuid));
      if (!repo) throw new Error(`no loaded repository named "${wanted || uuid}"`);
      await toggleMemory(repo);
    },
  });

  void commands.register('repos:stop', {
    label: "Repos: stop one of the active repository's running tasks",
    args: [
      {
        name: 'task',
        prompt: () => 'Stop which task?',
        complete: async () => (await stoppableTasks()).map(taskChoice),
      },
    ],
    handler: async (_mf, choice) => {
      const tasks = await stoppableTasks();
      const task = tasks.find((t) => taskChoice(t) === choice.trim());
      if (!task) throw new Error(`no stoppable task matching "${choice}"`);
      await stopTask(task.repo_uuid, task.id, task.kind);
    },
  });

  void commands.register('repos:resume', {
    label: 'Repos: resume tracking on the active repository',
    handler: async () => {
      await resumeWatch((await activeRepo()).uuid);
    },
  });

  void commands.register('repos:watch-exceeded', {
    label: 'Repos: list the subtrees left unwatched for want of watch budget',
    handler: async () => {
      await showExceeded((await activeRepo()).uuid);
    },
  });
  /** The repositories the daemon currently holds loaded. */
  async function loadedRepos() {
    return /** @type {Repo[]} */ ((await daemon.call('GET', '/repos')) ?? []);
  }

  /** The active repository's uuid and name, or null when there is none. */
  async function activeRepoOrNull() {
    const uuid = /** @type {string|null} */ ((await workspace.get('active_repo')) ?? null);
    if (!uuid) return null;
    const repo = (await loadedRepos()).find((r) => r.repo_uuid === uuid);
    return { uuid, name: repo?.name ?? uuid.slice(0, 8) };
  }

  /**
   * The active repository, or a throw — which the shell turns into the
   * status-bar error every other command's failure is reported with.
   */
  async function activeRepo() {
    const found = await activeRepoOrNull();
    if (!found) throw new Error('no active repository');
    return found;
  }

  /** Running/pending tasks of the active repository that can be cancelled. */
  async function stoppableTasks() {
    const { uuid } = await activeRepo();
    const tasks = /** @type {Task[]} */ ((await daemon.call('GET', '/tasks')) ?? []);
    return tasks.filter(
      (t) =>
        t.repo_uuid === uuid &&
        (t.status === 'running' || t.status === 'pending') &&
        t.cancellable,
    );
  }

  /** How a task reads in the completion — the same label its Stop button sits on. */
  function taskChoice(/** @type {Task} */ task) {
    return `${task.kind}: ${task.phase || task.status}`;
  }

  await refresh();

  // Keep the per-repo task blocks — and the paused-tracking notice, which a
  // stop from anywhere else also raises — live while the panel is mounted.
  const taskTimer = setInterval(() => {
    void pollTasks();
    void pollWatch();
    void pollLoading();
  }, taskPollMs);
  return () => clearInterval(taskTimer);
}

/** The message of a thrown daemon error (`{"error": …}` bodies arrive as Error). */

// duplicates panel: the repository's groups of byte-identical files, worst
// reclaimable space first (doc "duplicates panel"). Groups are collapsed; Enter
// expands one into its members' paths (and shows a member in the viewer panel), `+` marking a member that has
// other names (`mfr_links`) — removing that name frees nothing.
//
// Highlighting a row publishes it as `selected_metarecord` — a member, or the
// group itself on a header row, so the detail panel can show what the row
// summarises. The shared file actions therefore apply to a member as they do
// anywhere else.
//
// On top of them the panel owns one deletion action, `duplicates:keep`: trash
// every OTHER copy of the group under the cursor. The survivor is still the
// user's explicit choice — it is the row the cursor sits on — which is what the
// spec's "no remove all but one" was protecting; what it cost was making the
// obvious next step (five copies, keep this one) five separate confirmations.
// One copy goes through `item:delete`, as anywhere else. Either way the panel
// reads the groups again at once: the daemon re-counts a group — or dissolves
// it — in the trashing's own write (doc "Duplicate groups").

import { byId, el, field, formatSize, formatValue, viewerButtons, whereArg, wireTexts } from '/__ui.js';
import { createListCursor } from '/__list-cursor.js';
import { rowActionsProvider, baseName } from '/__file-actions.js';

const GROUP_QUERY = { type: 'eq', field: 'mf_schema', value: { type: 'string', value: 'duplicate_group' } };
const PAGE = 200;
/** The answer of `duplicates:keep walk` that keeps a group whole. A copy's
 *  path starts with `/`, so it cannot be one. */
const WALK_SKIP = 'skip';

/** The first value of `name` on a selected-fields record, as a number.
 *  @param {Metafolder.Metarecord} rec @param {string} name */
function num(rec, name) {
  const f = field(rec, name);
  // `Value` is a union and its `nothing` arm carries no payload, so narrow
  // before reading one.
  if (!f || f.value.type === 'nothing') return 0;
  const v = f.value.value;
  return typeof v === 'number' ? v : 0;
}

/** @param {Metafolder.Metarecord} rec @param {string} name */
function text(rec, name) {
  const f = field(rec, name);
  return f ? formatValue(f.value) : '';
}

/**
 * @typedef {{ uuid: string, path: string, absPath: string, linked: boolean }} Member
 * @typedef {{ uuid: string, hash: string, size: number, count: number,
 *   reclaimable: number, expanded: boolean, members: Member[] | null }} Group
 *
 * @param {ShadowRoot} root @param {MetafolderApi} metafolder
 */
export function mount(root, metafolder) {
  const { daemon, workspace, commands, statusBar } = metafolder;
  const statusMessageMs = metafolder.settings.statusMessageMs;

  /** @type {string|null} */
  let repo = null;
  /** The repository root, for the absolute path a file row must carry.
   *  @type {string|null} */
  let repoRoot = null;
  /** @type {Group[]} */
  let groups = [];
  /** Visible rows, group headers and expanded members interleaved.
   *  @type {{ group: Group, member: Member | null }[]} */
  let rows = [];
  let cursorIndex = -1;
  /** The value of the last `metarecords:dirty` we published ourselves, after a
   *  trashing we had already read the groups again for. */
  let ownNudge = 0;

  const entriesList = byId(root, 'entries');
  const placeholder = byId(root, 'placeholder');
  const statusLine = byId(root, 'status-line');

  function flatten() {
    rows = [];
    for (const group of groups) {
      rows.push({ group, member: null });
      if (group.expanded) {
        for (const member of group.members ?? []) rows.push({ group, member });
      }
    }
    if (cursorIndex >= rows.length) cursorIndex = rows.length - 1;
  }

  function render() {
    flatten();
    entriesList.replaceChildren();
    entriesList.hidden = rows.length === 0;
    placeholder.hidden = rows.length !== 0;
    if (rows.length === 0) {
      placeholder.textContent =
        repo === null ? 'No active repository.' : 'No duplicate groups — run a scan.';
    }
    rows.forEach((row, i) => {
      const li =
        row.member === null
          ? el('li', { class: i === cursorIndex ? 'cursor' : '' }, [
              // Unfolds in place (doc "Opening a row"): a click on the row
              // only selects it.
              el(
                'button',
                {
                  type: 'button',
                  class: 'twisty',
                  title: row.group.expanded ? 'Fold the group' : 'Unfold the group',
                  tabIndex: -1,
                  onmousedown: (/** @type {MouseEvent} */ event) => event.preventDefault(),
                  onclick: async (/** @type {MouseEvent} */ event) => {
                    event.stopPropagation();
                    await select(metafolder, i);
                    await activate();
                  },
                },
                row.group.expanded ? '▾' : '▸',
              ),
              el('span', { class: 'size reclaim' }, formatSize(row.group.reclaimable)),
              el('span', { class: 'size' }, formatSize(row.group.size)),
              el('span', { class: 'count' }, String(row.group.count)),
              el('span', { class: 'hash' }, row.group.hash),
            ])
          : el(
              'li',
              {
                class: `member${i === cursorIndex ? ' cursor' : ''}`,
                // What `/__file-actions.js` reads off the right-clicked row —
                // without it the shared metarecord/file menu finds nothing.
                'data-mf-uuid': row.member.uuid,
                ...(row.member.absPath
                  ? {
                      'data-mf-path': row.member.absPath,
                      'data-mf-name': baseName(row.member.absPath),
                    }
                  : {}),
              },
              [
                // doc "Opening a row"
                viewerButtons({
                  hasFile: Boolean(row.member.absPath),
                  hasMetarecord: true,
                  open: async (what) => {
                    await select(metafolder, i);
                    await commands.invoke(['panel:open', 'other', what]);
                  },
                }),
                el('span', { class: 'linked' }, row.member.linked ? '+' : ' '),
                el('span', { class: 'path' }, row.member.path),
              ],
            );
      li.dataset.mfRow = String(i);
      li.addEventListener('click', () => void select(metafolder, i));
      entriesList.appendChild(li);
    });
    const total = groups.reduce((n, g) => n + g.reclaimable, 0);
    statusLine.textContent =
      groups.length === 0
        ? ''
        : `${groups.length} group(s), ${formatSize(total)} reclaimable`;
  }

  // The rows are index-aligned with `rows`: moving the cursor retargets the
  // highlight, and the selection is published coalesced (doc "Moving the
  // cursor").
  const cursor = createListCursor({
    containers: () => [entriesList],
    // A member row is an ordinary metarecord selection, which is what makes
    // the shared file actions apply without this panel implementing any of
    // them. A group row publishes the *group* metarecord — it is one too
    // (hash, size, counters), and the detail panel is where its fields can be
    // read. Its paths too, so a viewer panel follows the cursor and `panel:open
    // … file` knows a group has none (doc "Opening a row").
    publish: async (_index, mf = metafolder) => {
      const row = rows[cursorIndex];
      if (row && repo !== null) {
        await mf.workspace.set('selected_metarecord', { uuid: row.member?.uuid ?? row.group.uuid, repo });
        await mf.workspace.set('selected_paths', row.member?.absPath ? [row.member.absPath] : []);
      }
    },
  });

  // What moves the cursor or acts takes the API it runs through: a command's
  // run (doc "Command transactions"), or the panel's own for a click.
  /** @param {MetafolderApi} mf @param {number} index */
  async function select(mf, index) {
    if (rows.length === 0) return;
    const next = Math.max(0, Math.min(index, rows.length - 1));
    if (next !== cursorIndex && !mf.workspace.mayMoveSelection()) return;
    cursorIndex = next;
    await cursor.move(cursorIndex, mf);
  }

  /** Enter: unfold or fold the group under the cursor; on a copy, show it in the
   *  viewer panel at `where` (doc "Opening a row").
   *  @param {MetafolderApi} mf @param {string} [where] `here`, `other` or `new` */
  async function open(mf, where = 'other') {
    const row = rows[cursorIndex];
    if (!row) return;
    if (row.member === null) await activate();
    else await mf.commands.invoke(['panel:open', where, 'viewer']);
  }

  /** `duplicates:toggle-group` (→, the twisty): expand or collapse the group under
   *  the cursor (on a member row, collapse its group — the way back out). */
  async function activate() {
    const row = rows[cursorIndex];
    if (!row) return;
    if (row.member === null) {
      row.group.expanded = !row.group.expanded;
      if (row.group.expanded && row.group.members === null) await loadMembers(row.group);
    } else {
      row.group.expanded = false;
      cursorIndex = rows.findIndex((r) => r.group === row.group && r.member === null);
    }
    render();
  }

  /** @param {Group} group */
  async function loadMembers(group) {
    const r = repo;
    if (r === null) return;
    const query = {
      type: 'eq',
      field: 'mfr_duplicate_group',
      value: { type: 'ref', value: group.uuid },
    };
    try {
      const page = /** @type {{results?: Metafolder.Metarecord[]}} */ (
        await daemon.call('POST', `/repos/${r}/query`, {
          query,
          select: ['mfr_path', 'mfr_links'],
          limit: PAGE,
        })
      );
      const records = page.results ?? [];
      const paths = /** @type {Record<string, unknown>} */ (
        await daemon.call('POST', `/repos/${r}/query/fields/resolve-tree`, { query })
      );
      group.members = records.map((rec) => {
        const rel = wireTexts(paths[rec.uuid])[0] ?? '';
        return {
          uuid: rec.uuid,
          path: rel === '' ? '(no path)' : rel,
          absPath: rel === '' || repoRoot === null ? '' : `${repoRoot}${rel}`,
          // More than one name for the file (`+`): removing this one frees
          // nothing.
          linked: field(rec, 'mfr_links') !== undefined,
        };
      });
    } catch (error) {
      await statusBar.error(error);
      group.members = [];
    }
  }

  /** The member under the cursor, or `null` with a status line explaining what
   *  the cursor should be on instead. */
  async function memberUnderCursor() {
    const row = rows[cursorIndex];
    if (!row || row.member === null) {
      await statusBar.message(
        'Expand a group (Enter) and put the cursor on a copy first',
        statusMessageMs,
      );
      return null;
    }
    return row;
  }

  /** `duplicates:keep` — keep the copy under the cursor, trash the group's
   *  others. The confirmation names them all: this is the one action here that
   *  touches more than one file. @param {MetafolderApi} mf */
  async function keepThisOne(mf) {
    const row = await memberUnderCursor();
    if (!row || row.member === null) return;
    const others = (row.group.members ?? []).filter((m) => m !== row.member);
    if (others.length === 0) return;
    const list = others.map((m) => `  ${m.path}`).join('\n');
    const freed = formatSize(row.group.reclaimable);
    if (
      !confirm(
        `Keep ${row.member.path}\n\nand send its ${others.length} other ` +
          `cop${others.length === 1 ? 'y' : 'ies'} to the trash?\n\n${list}\n\n` +
          `Up to ${freed} is reclaimed once the trash is pruned.`,
      )
    ) {
      return;
    }
    await trashMembers(mf, others);
  }

  /** The group a walk asks about: the one under the cursor, else the first —
   *  unfolded, the cursor on its row. `null` with no group left. */
  async function walkGroup() {
    const group = rows[cursorIndex]?.group ?? groups[0];
    if (!group) return null;
    if (!group.expanded || group.members === null) {
      group.expanded = true;
      if (group.members === null) await loadMembers(group);
      render();
    }
    await select(
      metafolder,
      rows.findIndex((row) => row.group === group && row.member === null),
    );
    return group;
  }

  /** `duplicates:keep walk <copy>`: keep `copy` in the group under the cursor,
   *  trash its others — no dialog, the copy named is the choice — or `skip` it;
   *  then put the cursor on the next group and ask again. The cursor is the
   *  walk's only state; Escape at the question ends it.
   *  @param {MetafolderApi} mf @param {string} copy */
  async function keepWalk(mf, copy) {
    const group = rows[cursorIndex]?.group;
    if (!group) {
      await statusBar.message('No duplicate group to walk', statusMessageMs);
      return;
    }
    const next = groups[groups.indexOf(group) + 1]?.uuid ?? null;
    if (copy === WALK_SKIP) {
      group.expanded = false;
      render();
    } else {
      const kept = (group.members ?? []).find((m) => m.path === copy);
      if (!kept) {
        await statusBar.error(`no copy "${copy}" in this group`);
        return;
      }
      const others = (group.members ?? []).filter((m) => m !== kept);
      if (others.length > 0 && !(await trashMembers(mf, others))) return;
    }
    const at = rows.findIndex((row) => row.group.uuid === next && row.member === null);
    if (next === null || at < 0) {
      await statusBar.message('Duplicates: every group walked', statusMessageMs);
      return;
    }
    await select(mf, at);
    void mf.commands.invoke(['duplicates:keep', 'walk']);
  }

  /** Trashes `victims` one by one, then reads the groups again. A failure
   *  stops the run — the ones already trashed still left the group. Whether
   *  every one went.
   *  @param {MetafolderApi} mf @param {Member[]} victims */
  async function trashMembers(mf, victims) {
    const r = repo;
    if (r === null) return false;
    /** @type {Member[]} */
    const gone = [];
    for (const victim of victims) {
      if (victim.absPath === '') {
        await statusBar.error(`no filesystem path for ${victim.path}`);
        continue;
      }
      try {
        await mf.trash.trashPath(r, victim.absPath);
        gone.push(victim);
      } catch (error) {
        await statusBar.error(error);
        break;
      }
    }
    if (gone.length === 0) return false;
    await load();
    await statusBar.message(
      `Trashed ${gone.length} cop${gone.length === 1 ? 'y' : 'ies'} — restore from the trash panel`,
      statusMessageMs,
    );
    ownNudge = Date.now();
    await mf.workspace.set('metarecords:dirty', ownNudge);
    return gone.length === victims.length;
  }

  async function load() {
    const r = repo;
    if (r === null) {
      groups = [];
      render();
      return;
    }
    try {
      const page = /** @type {{results?: Metafolder.Metarecord[]}} */ (
        await daemon.call('POST', `/repos/${r}/query`, {
          query: GROUP_QUERY,
          select: [
            'mfr_content_hash',
            'mfr_content_size',
            'mfr_duplicate_count',
            'mfr_duplicate_reclaimable',
          ],
          sort: [{ field: 'mfr_duplicate_reclaimable', order: 'desc' }],
          limit: PAGE,
        })
      );
      // A reload is not a reset: a scan finishing, or the watcher catching up
      // with a trash, must not fold the group the user is working inside.
      const open = new Set(groups.filter((g) => g.expanded).map((g) => g.uuid));
      const at = rows[cursorIndex];
      groups = (page.results ?? []).map((rec) => ({
        uuid: rec.uuid,
        hash: text(rec, 'mfr_content_hash'),
        size: num(rec, 'mfr_content_size'),
        count: num(rec, 'mfr_duplicate_count'),
        reclaimable: num(rec, 'mfr_duplicate_reclaimable'),
        expanded: open.has(rec.uuid),
        members: null,
      }));
      for (const group of groups) {
        if (group.expanded) await loadMembers(group);
      }
      restoreCursor(at);
    } catch (error) {
      await statusBar.error(error);
      return;
    }
    render();
  }

  /** Puts the cursor back on the row it was on before a reload, by identity
   *  rather than by index: rows come and go under it.
   *  @param {{ group: Group, member: Member | null } | undefined} at */
  function restoreCursor(at) {
    if (!at) return;
    flatten();
    const found = rows.findIndex(
      (row) =>
        row.group.uuid === at.group.uuid &&
        (at.member === null ? row.member === null : row.member?.uuid === at.member.uuid),
    );
    // The row itself may be gone (its copy was trashed): fall back to its group.
    cursorIndex =
      found >= 0 ? found : rows.findIndex((row) => row.group.uuid === at.group.uuid);
  }

  byId(root, 'refresh').addEventListener('click', () => void load());
  byId(root, 'scan').addEventListener('click', () => void commands.invoke(['mf:duplicate', 'scan']));

  // Read again on `view:refresh` (doc "Generic panel commands").
  metafolder.provide({ refresh: () => load() });
  // The cursor, for the generic commands (doc "Generic panel commands"). A
  // find jumps to a group by hash or to a member by path: a scan of a large
  // repository produces hundreds of groups, which is exactly when scrolling
  // stops being an option.
  metafolder.provide({
    index: () => cursorIndex,
    count: () => rows.length,
    select,
    entries: () =>
      rows.map((row) =>
        row.member === null
          ? { name: row.group.hash, label: `${row.group.hash} — ${row.group.count} copies` }
          : { name: row.member.path, label: row.member.path },
      ),
  });

  void commands.register('duplicates:toggle-group', {
    label: 'Duplicates: expand or collapse the group under the cursor',
    handler: () => activate(),
  });
  void commands.register('duplicates:activate', {
    label: 'Duplicates: unfold the group / show the copy (here / other / new)',
    args: [whereArg()],
    handler: (mf, where) => open(mf, where),
  });
  void commands.register('duplicates:keep', {
    label: 'Duplicates: keep the copy under the cursor, trash the others (walk: group by group)',
    args: [
      {
        name: 'mode',
        optional: true,
        prompt: () => 'Keep how? (walk)',
        complete: () => ['walk'],
      },
      {
        // Asked of each group in turn (doc "Deleting duplicate copies").
        name: 'copy',
        when: (/** @type {string[]} */ prior) => prior[0] === 'walk',
        prompt: async () => {
          const group = await walkGroup();
          if (!group) return 'No duplicate group to walk (Escape)';
          const at = groups.indexOf(group) + 1;
          return (
            `Keep which copy? (group ${at} of ${groups.length}, ` +
            `${formatSize(group.reclaimable)} reclaimable — or ${WALK_SKIP})`
          );
        },
        complete: async () => {
          const group = await walkGroup();
          return group ? [...(group.members ?? []).map((m) => m.path), WALK_SKIP] : [];
        },
      },
    ],
    handler: (mf, mode, copy) =>
      mode === 'walk' ? keepWalk(mf, copy ?? '') : keepThisOne(mf),
  });

  // Right-click a member row: this panel's own choice of survivor first (it is
  // what one comes here for), then the shared metarecord and file actions the
  // row provider already offers. The click moves the cursor, so the items act
  // on the row under the pointer and not on wherever the keyboard left off.
  const rowActions = rowActionsProvider(metafolder, () => repo);
  metafolder.contextMenu.addDefaultItems((event) => {
    const shared = rowActions(event);
    const clicked = event
      .composedPath()
      .find((node) => /** @type {HTMLElement} */ (node)?.dataset?.mfRow !== undefined);
    if (!clicked) return shared;
    const index = Number(/** @type {HTMLElement} */ (clicked).dataset.mfRow);
    void select(metafolder, index);
    const row = rows[index];
    if (!row?.member) return shared;
    const others = (row.group.members ?? []).length - 1;
    // Header-less, so /__menu.js keeps it at the top, above the shared
    // categories (this panel's own primary action).
    return [
      {
        label: `Keep this copy, trash the other ${others}`,
        command: 'duplicates:keep',
        action: () => void keepThisOne(metafolder),
      },
      ...shared,
    ];
  });

  async function start() {
    repo = /** @type {string|null} */ ((await workspace.get('active_repo')) ?? null);
    repoRoot = repo === null ? null : await daemon.repoRoot(repo).catch(() => null);
    await load();
  }

  const deferredStart = () => void start();
  workspace.onChange('active_repo', () => metafolder.whenVisible(deferredStart));
  // A scan or a trashing (`item:delete` included) writes group metarecords, so
  // the ordinary dirty flag is the signal to reload — no special coupling to
  // the scan command. Our own nudge we have already read for.
  workspace.onChange('metarecords:dirty', (value) => {
    if (value === ownNudge) return;
    if (repo !== null) void load();
  });
  metafolder.whenVisible(deferredStart);
}

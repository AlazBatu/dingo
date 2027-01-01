import type {
  RunRecord,
  SidebarGroup,
  SidebarGroupItem,
  SidebarHelpers,
  SidebarInput,
  SidebarOutsideHits,
  SidebarPlan,
  SidebarProject,
  SidebarRowItem
} from './types';

function runHaystack(r: RunRecord, packRoleLabel: SidebarHelpers['packRoleLabel']): string {
  const parts = [
    r.name,
    r.id,
    r.role,
    packRoleLabel(r.role),
    r.provider,
    r.watchdog,
    r.status,
    r.branch,
    r.base_branch,
    r.prompt,
    r.summary,
    r.error,
    r.project_root,
    r.private_folder || ''
  ];
  return parts
    .map((v) => (v === null || v === undefined ? '' : String(v).toLowerCase()))
    .join('\n');
}

function toHitSet(hits: ReadonlySet<string> | readonly string[]): ReadonlySet<string> {
  return hits instanceof Set ? hits : new Set(hits);
}

/**
 * Pure projection from sidebar state into the exact tree structure rendered inside #run-list.
 */
export function planSidebar(input: SidebarInput, helpers: SidebarHelpers): SidebarPlan {
  const byId = new Map<string, RunRecord>();
  const childrenOf = new Map<string, RunRecord[]>();
  for (const r of input.runs) {
    byId.set(r.id, r);
  }
  for (const r of input.runs) {
    const parentId = r.parent_run_id;
    if (parentId && byId.has(parentId)) {
      let list = childrenOf.get(parentId);
      if (!list) {
        list = [];
        childrenOf.set(parentId, list);
      }
      list.push(r);
    }
  }

  const ownPending = new Map<string, number>();
  for (const a of input.pendingApprovals) {
    ownPending.set(a.run_id, (ownPending.get(a.run_id) || 0) + 1);
  }
  const treePending = new Map<string, number>();
  function pendingTree(r: RunRecord, seen: Set<string>): number {
    const cached = treePending.get(r.id);
    if (cached !== undefined) return cached;
    if (seen.has(r.id)) return 0;
    seen.add(r.id);
    let n = ownPending.get(r.id) || 0;
    const kids = childrenOf.get(r.id);
    if (kids) {
      for (const k of kids) n += pendingTree(k, seen);
    }
    treePending.set(r.id, n);
    return n;
  }
  for (const r of input.runs) {
    pendingTree(r, new Set<string>());
  }

  const terms = input.search.toLowerCase().split(/\s+/).filter(Boolean);
  const filtering = terms.length > 0;
  const trimmedLower = input.search.trim().toLowerCase();
  const eventHits =
    filtering && input.searchHitQuery === trimmedLower ? toHitSet(input.searchHits) : null;
  const haystacks = new Map<string, string>();
  function haystackOf(r: RunRecord): string {
    let hay = haystacks.get(r.id);
    if (hay === undefined) {
      hay = runHaystack(r, helpers.packRoleLabel);
      haystacks.set(r.id, hay);
    }
    return hay;
  }
  function matches(r: RunRecord): boolean {
    if (input.filter === 'active' && !input.activeStatuses[r.status] && r.status !== 'waiting') {
      return false;
    }
    if (input.filter === 'ready_for_merge' && r.status !== 'ready_for_merge') return false;
    if (input.filter === 'done' && r.status !== 'completed') return false;
    if (input.filter === 'failed' && r.status !== 'failed') return false;
    if (input.filter === 'cancelled' && r.status !== 'cancelled') return false;
    if (!filtering) return true;
    if (eventHits && eventHits.has(r.id)) return true;
    const hay = haystackOf(r);
    return terms.every((t) => hay.indexOf(t) >= 0);
  }

  const roots = input.runs.filter((r) => {
    if (r.trigger === 'bot_chat') return false;
    return !r.parent_run_id || !byId.has(r.parent_run_id);
  });

  const projectsMap = new Map<string, RunRecord[]>();
  for (const root of roots) {
    const path = root.project_root || '';
    let group = projectsMap.get(path);
    if (!group) {
      group = [];
      projectsMap.set(path, group);
    }
    group.push(root);
  }

  let selectedRoot = input.selectedId;
  for (let hop = 0; hop < 16 && selectedRoot; hop++) {
    const cur = byId.get(selectedRoot);
    if (!cur || !cur.parent_run_id || !byId.has(cur.parent_run_id)) break;
    selectedRoot = cur.parent_run_id;
  }

  function rank(r: RunRecord): number {
    if (input.activeStatuses[r.status]) return 0;
    if (treePending.get(r.id)) return 0;
    if (r.id === input.selectedId) return 1;
    return 2;
  }

  let rendered = 0;
  const visibleIds: string[] = [];
  const projects: SidebarProject[] = [];

  type BranchNode = {
    run: RunRecord;
    depth: number;
    childCount: number;
    expanded: boolean;
    descendants: BranchNode[];
  };

  function branch(run: RunRecord, depth: number): BranchNode | null {
    const kids = childrenOf.get(run.id) || [];
    const sorted = kids
      .slice()
      .sort((a, b) => rank(a) - rank(b) || b.created_at_ms - a.created_at_ms);
    const descendants: BranchNode[] = [];
    for (const child of sorted) {
      const node = branch(child, depth + 1);
      if (node) descendants.push(node);
    }
    if (!matches(run) && !descendants.length) return null;
    const explicit = input.expandedParents[run.id];
    const expanded =
      explicit !== undefined
        ? !!explicit
        : run.id === selectedRoot ||
          ((filtering || input.filter !== 'all') && descendants.length > 0);
    return { run, depth, childCount: kids.length, expanded, descendants };
  }

  function emitBranch(node: BranchNode, items: SidebarGroupItem[]): void {
    const { run, depth, childCount, expanded, descendants } = node;
    rendered++;
    visibleIds.push(run.id);
    const isChild = depth > 0;
    const selected = input.selectedId === run.id;
    const pending = expanded ? ownPending.get(run.id) || 0 : treePending.get(run.id) || 0;
    const sign = helpers.runSign(run);
    const routing = run.routing || {};
    const title = [
      helpers.runName(run),
      helpers.packRoleLabel(run.role),
      helpers.modelLabel(routing.provider || run.provider, routing.model),
      helpers.statusLabel(run.status),
      helpers.taskSummary(run)
    ]
      .filter(Boolean)
      .join('\n');
    const row: SidebarRowItem = {
      kind: 'row',
      key: `r:${run.id}`,
      run,
      depth,
      isChild,
      selected,
      tabIndex: selected ? 0 : -1,
      paddingLeft: depth > 0 ? `${12 + 14 * (Math.min(depth, 4) - 1)}px` : null,
      avatarKey: helpers.avatarKey(run),
      mood: sign.mood,
      displayName: isChild ? helpers.runName(run) : helpers.sessionTitle(run),
      childCount,
      expanded,
      twistLabel:
        childCount > 0 ? `${expanded ? 'Hide ' : 'Show '}${helpers.plural(childCount, 'agent')}` : '',
      pending,
      pendingText: pending > 0 ? `Needs you${pending > 1 ? ` (${pending})` : ''}` : '',
      pendingTitle:
        pending > 0 ? `${helpers.plural(pending, 'permission request')} waiting` : '',
      stateText: sign.text,
      stateClass: sign.tone ? `run-state ${sign.tone}` : 'run-state',
      title
    };
    items.push(row);
    if (!expanded) return;
    const fold = !filtering && descendants.length > 6 && !input.allAgents[run.id];
    const shown = fold ? descendants.slice(0, 5) : descendants;
    for (const child of shown) {
      emitBranch(child, items);
    }
    if (descendants.length <= 6 || filtering) return;
    items.push({
      kind: 'more',
      key: `m:${run.id}`,
      parentId: run.id,
      fold,
      label: fold ? `Show ${descendants.length - 5} more` : 'Show fewer'
    });
  }

  for (const [path, sessions] of projectsMap.entries()) {
    const closed = !!input.closedProjects[path] && !filtering && input.filter === 'all';
    const groups: SidebarGroup[] = [];
    let hasVisibleRoot = false;
    for (const root of sessions) {
      const node = branch(root, 0);
      if (!node) continue;
      hasVisibleRoot = true;
      if (closed) continue;
      const items: SidebarGroupItem[] = [];
      emitBranch(node, items);
      groups.push({
        id: root.id,
        on: root.id === selectedRoot && input.page === 'session',
        items
      });
    }
    if (!hasVisibleRoot) continue;
    const first = sessions[0];
    const label = first ? helpers.projectName(first) : 'Local';
    const title = first && first.private ? label : path;
    projects.push({ path, label, title, closed, groups });
  }

  const emptyKind = rendered === 0 ? (input.runs.length === 0 ? 'none' : 'no-match') : null;

  const canLoadOlder = input.runs.length >= input.runLimit && input.runLimit < input.runLimitMax;
  const loadOlder = canLoadOlder
    ? (() => {
        const step = Math.min(input.runLimitStep, input.runLimitMax - input.runLimit);
        return {
          step,
          label: `Load older sessions (+${step})`,
          ariaLabel: `Load older sessions, ${step} more`
        };
      })()
    : null;

  let outsideHits: SidebarOutsideHits | null = null;
  if (eventHits) {
    let outside = 0;
    for (const id of eventHits) {
      if (!byId.has(id)) outside++;
    }
    if (outside > 0) {
      if (input.runLimit < input.runLimitMax) {
        const step = Math.min(input.runLimitStep, input.runLimitMax - input.runLimit);
        outsideHits = {
          count: outside,
          canLoadMore: true,
          label: `${outside} match(es) outside the loaded list (+${step})`,
          ariaLabel: `Load older sessions to see ${outside} matching session(s)`
        };
      } else {
        outsideHits = {
          count: outside,
          canLoadMore: false,
          label: `${outside} match(es) outside the ${input.runLimitMax}-run window`,
          ariaLabel: ''
        };
      }
    }
  }

  return {
    projects,
    visibleIds,
    emptyKind,
    loadOlder,
    outsideHits,
    page: input.page,
    selectedId: input.selectedId
  };
}

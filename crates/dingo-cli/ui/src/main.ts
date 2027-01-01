import { flushSync, mount, unmount } from 'svelte';
import SessionList from './SessionList.svelte';
import { planSidebar } from './plan';
import type { SidebarHelpers, SidebarInput, SidebarPlan } from './types';

export { planSidebar } from './plan';
export type {
  PendingApproval,
  RunRecord,
  RunRouting,
  RunSign,
  SidebarGroup,
  SidebarGroupItem,
  SidebarHelpers,
  SidebarInput,
  SidebarMoreItem,
  SidebarOutsideHits,
  SidebarPlan,
  SidebarProject,
  SidebarRowItem
} from './types';

export interface SessionListHandle {
  update: (input: SidebarInput) => string[];
  syncStates: () => void;
  destroy: () => void;
}

const EMPTY_PLAN: SidebarPlan = {
  projects: [],
  visibleIds: [],
  emptyKind: null,
  loadOlder: null,
  outsideHits: null,
  page: 'session',
  selectedId: null
};

export function mountSessionList(target: HTMLElement, helpers: SidebarHelpers): SessionListHandle {
  const instance = mount(SessionList, {
    target,
    props: {
      initialPlan: EMPTY_PLAN,
      helpers
    }
  }) as ReturnType<typeof mount> & { setPlan: (next: SidebarPlan) => void };
  let lastPlan: SidebarPlan | null = null;
  let lastSelectedId: string | null = null;

  function update(input: SidebarInput): string[] {
    const active = document.activeElement;
    let focusId: string | null = null;
    let focusTwist = false;
    if (active && target.contains(active)) {
      focusTwist = active.classList.contains('twist-btn');
      const rowEl = active.closest ? active.closest('.run-row') : null;
      if (rowEl) focusId = rowEl.getAttribute('data-run-id');
    }

    const selectionChanged = input.selectedId !== lastSelectedId;
    lastSelectedId = input.selectedId;
    const plan = planSidebar(input, helpers);
    lastPlan = plan;
    flushSync(() => {
      instance.setPlan(plan);
    });

    if (focusId) {
      const selectedVisible = !!(
        input.selectedId && plan.visibleIds.indexOf(input.selectedId) >= 0
      );
      const focusVisible = plan.visibleIds.indexOf(focusId) >= 0;
      const focusTargetId =
        selectionChanged && selectedVisible
          ? input.selectedId
          : focusVisible
            ? focusId
            : selectedVisible
              ? input.selectedId
              : null;
      const stillFocused = focusTargetId === focusId && document.activeElement === active;
      if (focusTargetId && !stillFocused) {
        const rows = target.querySelectorAll('.run-row');
        for (let i = 0; i < rows.length; i++) {
          const row = rows[i]!;
          if (row.getAttribute('data-run-id') !== focusTargetId) continue;
          // A session whose last agent is gone has no count button, so its row takes the focus.
          const twist =
            focusTwist && focusTargetId === focusId
              ? row.querySelector<HTMLElement>('.twist-btn')
              : null;
          (twist ?? (row as HTMLElement)).focus();
          break;
        }
      }
    }

    return plan.visibleIds;
  }

  function syncStates(): void {
    if (!lastPlan) return;
    let changed = false;
    const nextProjects = lastPlan.projects.map((project) => {
      let projectChanged = false;
      const nextGroups = project.groups.map((group) => {
        let groupChanged = false;
        const nextItems = group.items.map((item) => {
          if (item.kind !== 'row') return item;
          const currentRun = helpers.getRun(item.run.id);
          if (!currentRun) return item;
          const sign = helpers.runSign(currentRun);
          const stateClass = sign.tone ? `run-state ${sign.tone}` : 'run-state';
          if (
            item.stateText === sign.text &&
            item.stateClass === stateClass &&
            item.mood === sign.mood
          ) {
            return item;
          }
          groupChanged = true;
          return { ...item, run: currentRun, stateText: sign.text, stateClass, mood: sign.mood };
        });
        if (!groupChanged) return group;
        projectChanged = true;
        return { ...group, items: nextItems };
      });
      if (!projectChanged) return project;
      changed = true;
      return { ...project, groups: nextGroups };
    });
    if (!changed) return;
    lastPlan = { ...lastPlan, projects: nextProjects };
    flushSync(() => {
      instance.setPlan(lastPlan!);
    });
  }

  function destroy(): void {
    lastPlan = null;
    lastSelectedId = null;
    void unmount(instance);
  }

  return { update, syncStates, destroy };
}

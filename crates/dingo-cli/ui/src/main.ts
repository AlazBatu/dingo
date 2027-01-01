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

  function update(input: SidebarInput): string[] {
    const active = document.activeElement;
    let focusId: string | null = null;
    let focusTwist = false;
    if (active && target.contains(active)) {
      focusTwist = active.classList.contains('twist-btn');
      const rowEl = active.closest ? active.closest('.run-row') : null;
      if (rowEl) focusId = rowEl.getAttribute('data-run-id');
    }

    const plan = planSidebar(input, helpers);
    flushSync(() => {
      instance.setPlan(plan);
    });

    if (focusId) {
      const focusTargetId =
        input.selectedId && plan.visibleIds.indexOf(input.selectedId) >= 0
          ? input.selectedId
          : focusId;
      const stillFocused = focusTargetId === focusId && document.activeElement === active;
      if (!stillFocused) {
        const rows = target.querySelectorAll('.run-row');
        for (let i = 0; i < rows.length; i++) {
          const row = rows[i]!;
          if (row.getAttribute('data-run-id') !== focusTargetId) continue;
          const focusEl =
            focusTwist && focusTargetId === focusId
              ? row.querySelector<HTMLElement>('.twist-btn')
              : (row as HTMLElement);
          if (focusEl) focusEl.focus();
          break;
        }
      }
    }

    return plan.visibleIds;
  }

  function destroy(): void {
    void unmount(instance);
  }

  return { update, destroy };
}

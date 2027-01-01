<script lang="ts">
  import type { SidebarHelpers, SidebarPlan, SidebarRowItem } from './types';

  interface Props {
    initialPlan: SidebarPlan;
    helpers: SidebarHelpers;
  }

  let { initialPlan, helpers }: Props = $props();
  // svelte-ignore state_referenced_locally
  let plan = $state.raw<SidebarPlan>(initialPlan);

  export function setPlan(next: SidebarPlan): void {
    plan = next;
  }

  function headingIcon(name: string) {
    return (buttonEl: HTMLButtonElement) => {
      const svg = helpers.icon(name);
      buttonEl.prepend(svg);
      return () => {
        svg.remove();
      };
    };
  }

  function rowAvatar(getItem: () => SidebarRowItem) {
    return (rowEl: HTMLDivElement) => {
      let currentKey = '';
      let currentMood = '';
      let node: HTMLElement | null = null;
      $effect(() => {
        const it = getItem();
        if (it.avatarKey !== currentKey || !node) {
          currentKey = it.avatarKey;
          currentMood = it.mood;
          const nextNode = helpers.runAvatar(it.run, 20);
          nextNode.classList.add('run-row-avatar');
          if (node) {
            node.replaceWith(nextNode);
          } else {
            rowEl.prepend(nextNode);
          }
          node = nextNode;
        } else if (it.mood !== currentMood) {
          currentMood = it.mood;
          helpers.updateAvatarMood(node, it.mood);
        }
      });
      return () => {
        node?.remove();
        node = null;
      };
    };
  }

  function choose(item: SidebarRowItem, again: boolean): void {
    if (plan.selectedId !== item.run.id || plan.page !== 'session' || !item.childCount) {
      helpers.selectRun(item.run.id);
      return;
    }
    if (again) return;
    helpers.toggleParent(item.run.id, !item.expanded);
  }

  function onRowKeydown(ev: KeyboardEvent, item: SidebarRowItem): void {
    if (ev.target !== ev.currentTarget || (ev.key !== 'Enter' && ev.key !== ' ')) return;
    ev.preventDefault();
    choose(item, ev.repeat);
  }

  function onTwistClick(ev: MouseEvent, item: SidebarRowItem): void {
    ev.stopPropagation();
    helpers.toggleParent(item.run.id, !item.expanded);
  }
</script>

{#each plan.projects as project (project.path)}
  <button
    class="project-heading"
    type="button"
    title={project.title}
    aria-expanded={project.closed ? 'false' : 'true'}
    {@attach headingIcon('down')}
    onclick={() => helpers.toggleProject(project.path)}
  ><span>{project.label}</span></button>
  {#each project.groups as group (group.id)}
    <div class={['run-group', group.on && 'on']} role="none">
      {#each group.items as item (item.key)}
        {#if item.kind === 'row'}
          <div
            class={['run-row', item.isChild && 'child', item.selected && 'selected']}
            role="treeitem"
            data-run-id={item.run.id}
            aria-selected={item.selected ? 'true' : 'false'}
            aria-level={item.depth + 1}
            aria-expanded={item.childCount > 0 ? (item.expanded ? 'true' : 'false') : undefined}
            data-pending-approvals={item.pending > 0 ? String(item.pending) : undefined}
            tabindex={item.tabIndex}
            title={item.title}
            style:padding-left={item.paddingLeft}
            {@attach rowAvatar(() => item)}
            onclick={(ev) => choose(item, ev.detail > 1)}
            onkeydown={(ev) => onRowKeydown(ev, item)}
          ><span class="run-name">{item.displayName}</span>{#if item.childCount > 0}<button
              class="twist-btn"
              type="button"
              aria-expanded={item.expanded ? 'true' : 'false'}
              aria-label={item.twistLabel}
              title={item.twistLabel}
              onclick={(ev) => onTwistClick(ev, item)}
            >{item.childCount}</button>{/if}{#if item.pending > 0}<span
              class="run-state need session-approval-badge"
              title={item.pendingTitle}
            >{item.pendingText}</span>{:else}<span
              class={item.stateClass}
              data-run-state={item.run.id}
            >{item.stateText}</span>{/if}</div>
        {:else}
          <button
            class="run-more"
            type="button"
            onclick={() => helpers.toggleAllAgents(item.parentId, item.fold)}
          >{item.label}</button>
        {/if}
      {/each}
    </div>
  {/each}
{/each}

{#if plan.emptyKind === 'none'}
  <div class="run-list-empty"><strong>No sessions yet</strong>Describe a task to start the first one.</div>
{:else if plan.emptyKind === 'no-match'}
  <div class="run-list-empty">No sessions match.</div>
{/if}

{#if plan.loadOlder}
  <button
    class="run-list-more"
    type="button"
    aria-label={plan.loadOlder.ariaLabel}
    onclick={() => helpers.loadOlderRuns()}
  >{plan.loadOlder.label}</button>
{/if}

{#if plan.outsideHits}
  {#if plan.outsideHits.canLoadMore}
    <button
      class="run-list-more"
      type="button"
      aria-label={plan.outsideHits.ariaLabel}
      onclick={() => helpers.loadOlderRuns()}
    >{plan.outsideHits.label}</button>
  {:else}
    <div class="run-list-more" role="status">{plan.outsideHits.label}</div>
  {/if}
{/if}

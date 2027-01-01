export interface RunRouting {
  provider?: string;
  model?: string;
}

export interface RunRecord {
  id: string;
  name?: string | null;
  parent_run_id?: string | null;
  trigger?: string | null;
  status: string;
  role?: string | null;
  provider?: string | null;
  watchdog?: string | null;
  branch?: string | null;
  base_branch?: string | null;
  prompt?: string | null;
  summary?: string | null;
  error?: string | null;
  project_root?: string | null;
  private_folder?: string | null;
  private?: boolean;
  created_at_ms: number;
  updated_at_ms?: number | null;
  bot_id?: string | null;
  routing?: RunRouting | null;
  generated_name?: boolean;
}

export interface PendingApproval {
  run_id: string;
}

export interface RunSign {
  mood: string;
  text: string;
  tone: string;
}

export interface SidebarInput {
  runs: readonly RunRecord[];
  selectedId: string | null;
  page: string;
  filter: string;
  search: string;
  searchHitQuery: string;
  searchHits: ReadonlySet<string> | readonly string[];
  pendingApprovals: readonly PendingApproval[];
  expandedParents: Readonly<Record<string, boolean>>;
  closedProjects: Readonly<Record<string, number | boolean>>;
  allAgents: Readonly<Record<string, boolean>>;
  runLimit: number;
  runLimitStep: number;
  runLimitMax: number;
  activeStatuses: Readonly<Record<string, number | boolean>>;
}

export interface SidebarHelpers {
  getRun: (runId: string) => RunRecord | null | undefined;
  runAvatar: (run: RunRecord, size: number) => HTMLElement;
  avatarKey: (run: RunRecord) => string;
  updateAvatarMood: (node: HTMLElement, mood: string) => void;
  runSign: (run: RunRecord) => RunSign;
  runName: (run: RunRecord) => string;
  sessionTitle: (run: RunRecord) => string;
  projectName: (run: RunRecord) => string;
  packRoleLabel: (role: string | null | undefined) => string;
  modelLabel: (provider: string | null | undefined, model: string | null | undefined) => string;
  statusLabel: (status: string) => string;
  taskSummary: (run: RunRecord) => string;
  plural: (n: number, one: string, many?: string) => string;
  icon: (name: string) => Element;
  selectRun: (runId: string) => void;
  toggleProject: (path: string) => void;
  toggleParent: (runId: string, expanded: boolean) => void;
  toggleAllAgents: (runId: string, showAll: boolean) => void;
  loadOlderRuns: () => void;
}

export interface SidebarRowItem {
  kind: 'row';
  key: string;
  run: RunRecord;
  depth: number;
  isChild: boolean;
  selected: boolean;
  tabIndex: number;
  paddingLeft: string | null;
  avatarKey: string;
  mood: string;
  displayName: string;
  childCount: number;
  expanded: boolean;
  twistLabel: string;
  pending: number;
  pendingText: string;
  pendingTitle: string;
  stateText: string;
  stateClass: string;
  title: string;
}

export interface SidebarMoreItem {
  kind: 'more';
  key: string;
  parentId: string;
  fold: boolean;
  label: string;
}

export type SidebarGroupItem = SidebarRowItem | SidebarMoreItem;

export interface SidebarGroup {
  id: string;
  on: boolean;
  items: SidebarGroupItem[];
}

export interface SidebarProject {
  path: string;
  label: string;
  title: string;
  closed: boolean;
  groups: SidebarGroup[];
}

export interface SidebarOutsideHits {
  count: number;
  canLoadMore: boolean;
  label: string;
  ariaLabel: string;
}

export interface SidebarPlan {
  projects: SidebarProject[];
  visibleIds: string[];
  emptyKind: 'none' | 'no-match' | null;
  loadOlder: { step: number; label: string; ariaLabel: string } | null;
  outsideHits: SidebarOutsideHits | null;
  page: string;
  selectedId: string | null;
}

type ViewId =
  | 'postgres'
  | 'mongodb'
  | 'terminal'
  | 'er'
  | 'minio'
  | 'mssql'
  | 'redis'
  | 'rabbitmq'
  | 'jenkins';

type ResultTab = 'orders' | 'output';
type MongoMode = 'find' | 'aggregate';
type MongoDisplay = 'table' | 'json';

interface WorkbenchState {
  view: ViewId;
  split: 'bottom' | 'right';
  copilotOpen: boolean;
  sidebarOpen: boolean;
  activeResultTab: ResultTab;
  ordersVisible: number;
  mongoMode: MongoMode;
  mongoDisplay: MongoDisplay;
  mongoVisible: number;
  erZoom: number;
  erFit: number;
  s3Selected: HTMLButtonElement | null;
}

const VIEW_CRUMBS: Record<ViewId, string> = {
  postgres: 'shop-prod / public.orders',
  mongodb: 'mongo-prod / shop.orders',
  terminal: 'prod-cluster · payments',
  er: 'shop-prod / public · schema',
  minio: 'prod-exports / exports/2026/',
  mssql: 'billing-dev / dbo.invoices',
  redis: 'cache-dev / db0',
  rabbitmq: 'orders-retry / queues',
  jenkins: 'deploy-pipeline / #418',
};

const VIEW_PROFILE: Record<ViewId, { name: string; env: 'PROD' | 'DEV' }> = {
  postgres: { name: 'shop-prod', env: 'PROD' },
  mongodb: { name: 'mongo-prod', env: 'PROD' },
  terminal: { name: 'prod-cluster', env: 'PROD' },
  er: { name: 'shop-prod', env: 'PROD' },
  minio: { name: 'prod-exports', env: 'PROD' },
  mssql: { name: 'billing-dev', env: 'DEV' },
  redis: { name: 'cache-dev', env: 'DEV' },
  rabbitmq: { name: 'orders-retry', env: 'DEV' },
  jenkins: { name: 'deploy-pipeline', env: 'DEV' },
};

const EXTRA_TABS: Partial<Record<ViewId, { label: string; icon: string; crumb: string }>> = {
  mssql: { label: 'invoices', icon: '/icons/services/mssql.svg', crumb: VIEW_CRUMBS.mssql },
  redis: { label: 'cache-dev', icon: '/icons/services/redis.svg', crumb: VIEW_CRUMBS.redis },
  rabbitmq: { label: 'orders-retry', icon: '/icons/services/rabbitmq.svg', crumb: VIEW_CRUMBS.rabbitmq },
  jenkins: { label: 'deploy-pipeline', icon: '/icons/services/jenkins.svg', crumb: VIEW_CRUMBS.jenkins },
};

const SQL_VIEWS: ReadonlySet<ViewId> = new Set(['postgres', 'mssql']);

const state: WorkbenchState = {
  view: 'postgres',
  split: 'bottom',
  copilotOpen: true,
  sidebarOpen: true,
  activeResultTab: 'orders',
  ordersVisible: 100,
  mongoMode: 'find',
  mongoDisplay: 'table',
  mongoVisible: 5,
  erZoom: 1,
  erFit: 0.74,
  s3Selected: null,
};

function $<T extends HTMLElement = HTMLElement>(
  selector: string,
  root: ParentNode = document,
): T | null {
  return root.querySelector<T>(selector);
}

function $$<T extends Element = HTMLElement>(selector: string, root: ParentNode = document): T[] {
  return Array.from(root.querySelectorAll<T>(selector));
}

/* -------------------------------------------------------------------------- */
/*  View switching                                                            */
/* -------------------------------------------------------------------------- */

function updateExtraTab(view: ViewId): void {
  const extra = $<HTMLButtonElement>('.wb-dock-tab-extra');
  if (!extra) return;
  const info = EXTRA_TABS[view];
  if (!info) {
    extra.hidden = true;
    extra.dataset.view = '';
    return;
  }
  extra.hidden = false;
  extra.dataset.view = view;
  extra.dataset.crumb = info.crumb;
  extra.title = info.label;
  const img = $<HTMLImageElement>('img', extra);
  if (img) img.src = info.icon;
  const label = $('.wb-dock-tab-title', extra);
  if (label) label.textContent = info.label;
}

function moveDockTabs(view: ViewId): void {
  const dockTabs = $('.wb-dock-tabs');
  if (!dockTabs) return;
  const panel = $(`[data-view-panel="${view}"]`);
  const host = panel ? $('[data-dock-host]', panel) : null;
  if (!host) return;
  if (dockTabs.parentElement === host && host.firstElementChild === dockTabs) return;
  const hadFocus = dockTabs.contains(document.activeElement);
  host.insertBefore(dockTabs, host.firstChild);
  if (hadFocus) {
    $<HTMLButtonElement>('.wb-dock-tab.is-active', dockTabs)?.focus({ preventScroll: true });
  }
}

function setActiveView(view: ViewId): void {
  state.view = view;
  updateExtraTab(view);
  moveDockTabs(view);

  $$<HTMLElement>('[data-view-panel]').forEach((panel) => {
    panel.classList.toggle('is-active', panel.dataset.viewPanel === view);
  });

  $$<HTMLButtonElement>('.wb-dock-tab').forEach((tab) => {
    const active = !tab.hidden && tab.dataset.view === view;
    tab.classList.toggle('is-active', active);
    tab.setAttribute('aria-selected', active ? 'true' : 'false');
  });

  const explorerView: ViewId = view === 'er' ? 'postgres' : view;
  $$<HTMLButtonElement>('.wb-conn').forEach((conn) => {
    conn.classList.toggle('is-active', conn.dataset.view === explorerView);
  });

  $$<HTMLElement>('.wb-table-row').forEach((row) => {
    row.classList.remove('is-selected-row');
  });

  const profile = VIEW_PROFILE[view];
  const profileEl = $('[data-wb-profile]');
  if (profileEl) profileEl.textContent = profile.name;
  const envEl = $('[data-wb-env]');
  if (envEl) {
    envEl.textContent = profile.env;
    envEl.classList.toggle('prod', profile.env === 'PROD');
    envEl.classList.toggle('dev', profile.env === 'DEV');
  }

  const splitBtn = $<HTMLButtonElement>('[data-split-toggle]');
  if (splitBtn) splitBtn.hidden = !SQL_VIEWS.has(view);

  if (view === 'er') {
    window.requestAnimationFrame(computeErFit);
  }

  if (view === 'terminal') {
    const termBody = $('[data-term-body]');
    if (termBody) termBody.scrollTop = termBody.scrollHeight;
  }
}

function initTabs(): void {
  const dockTabs = $$<HTMLButtonElement>('.wb-dock-tab');

  dockTabs.forEach((tab) => {
    tab.addEventListener('click', () => {
      const view = tab.dataset.view as ViewId | undefined;
      if (view) setActiveView(view);
    });
  });

  document.addEventListener('keydown', (event) => {
    if (event.key !== 'ArrowRight' && event.key !== 'ArrowLeft') return;
    const visibleTabs = $$<HTMLButtonElement>('.wb-dock-tab').filter((tab) => !tab.hidden);
    const current = document.activeElement as HTMLElement | null;
    const index = visibleTabs.findIndex((tab) => tab === current);
    if (index < 0) return;
    event.preventDefault();
    const offset = event.key === 'ArrowRight' ? 1 : -1;
    const next = visibleTabs[(index + offset + visibleTabs.length) % visibleTabs.length];
    const view = next.dataset.view as ViewId | undefined;
    if (view) setActiveView(view);
    next.focus({ preventScroll: true });
  });
}

function initSidebarToggle(): void {
  const windowEl = $('#wb-window');
  const toggle = $<HTMLButtonElement>('[data-sidebar-toggle]');
  const explorer = $<HTMLElement>('.wb-explorer');
  if (!windowEl || !toggle) return;

  const syncSidebar = (): void => {
    windowEl.dataset.sidebar = state.sidebarOpen ? 'open' : 'closed';
    toggle.setAttribute('aria-pressed', state.sidebarOpen ? 'true' : 'false');
    if (explorer) {
      explorer.toggleAttribute('inert', !state.sidebarOpen);
      if (state.sidebarOpen) explorer.removeAttribute('aria-hidden');
      else explorer.setAttribute('aria-hidden', 'true');
    }
  };

  toggle.addEventListener('click', () => {
    state.sidebarOpen = !state.sidebarOpen;
    syncSidebar();
  });
}

function initExplorer(): void {
  const list = $('#wb-explorer-list');
  const search = $<HTMLInputElement>('#wb-explorer-search');
  if (!list) return;

  const empty = $('[data-explorer-empty]', list);
  const groups = $$<HTMLElement>('[data-group]', list);
  const conns = $$<HTMLButtonElement>('.wb-conn', list);
  const tableRows = $$<HTMLButtonElement>('.wb-table-row', list);

  $$<HTMLButtonElement>('[data-group-toggle]', list).forEach((toggle) => {
    toggle.addEventListener('click', () => {
      const group = toggle.closest<HTMLElement>('[data-group]');
      if (!group) return;
      const collapsed = group.classList.toggle('is-collapsed');
      toggle.setAttribute('aria-expanded', collapsed ? 'false' : 'true');
    });
  });

  $$<HTMLButtonElement>('[data-tree-toggle]', list).forEach((toggle) => {
    toggle.addEventListener('click', (event) => {
      event.stopPropagation();
      const node = toggle.closest<HTMLElement>('[data-tree-node]');
      if (!node) return;
      const collapsed = node.classList.toggle('is-collapsed');
      toggle.setAttribute('aria-expanded', collapsed ? 'false' : 'true');
    });
  });

  const applyFilter = (): void => {
    const query = (search?.value ?? '').trim().toLowerCase();
    const tokens = query ? query.split(/\s+/) : [];
    let totalVisible = 0;

    groups.forEach((group) => {
      let groupVisible = 0;
      $$<HTMLButtonElement>('.wb-conn', group).forEach((conn) => {
        const haystack = `${conn.dataset.search ?? ''} ${conn.textContent ?? ''}`.toLowerCase();
        const match = tokens.length === 0 || tokens.every((token) => haystack.includes(token));
        const wrap = conn.closest<HTMLElement>('[data-conn-wrap]') ?? conn;
        wrap.hidden = !match;
        if (match) {
          groupVisible += 1;
          totalVisible += 1;
        }
      });

      group.hidden = groupVisible === 0;
      if (tokens.length > 0 && groupVisible > 0) {
        group.classList.remove('is-collapsed');
        const toggle = $<HTMLButtonElement>('[data-group-toggle]', group);
        toggle?.setAttribute('aria-expanded', 'true');
      }
    });

    if (empty) empty.hidden = totalVisible !== 0;
  };

  search?.addEventListener('input', applyFilter);
  search?.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && search.value) {
      search.value = '';
      applyFilter();
    }
  });

  conns.forEach((conn) => {
    conn.addEventListener('click', () => {
      const view = conn.dataset.view as ViewId | undefined;
      if (!view) return;
      setActiveView(view);
    });
  });

  tableRows.forEach((row) => {
    row.addEventListener('click', () => {
      const view = row.dataset.view as ViewId | undefined;
      if (!view) return;
      setActiveView(view);
      row.classList.add('is-selected-row');
    });
  });

  applyFilter();
}

function initSplitToggle(): void {
  const windowEl = $('#wb-window');
  const toggle = $<HTMLButtonElement>('[data-split-toggle]');
  if (!windowEl || !toggle) return;

  toggle.addEventListener('click', () => {
    state.split = state.split === 'bottom' ? 'right' : 'bottom';
    windowEl.dataset.split = state.split;
    toggle.setAttribute('aria-pressed', state.split === 'right' ? 'true' : 'false');
    toggle.classList.toggle('is-on', state.split === 'right');
    const label = state.split === 'right' ? 'Dock results at bottom' : 'Dock results on right';
    toggle.setAttribute('aria-label', label);
    toggle.setAttribute('title', label);
  });
}

function setCopilotOpen(open: boolean): void {
  state.copilotOpen = open;
  const body = $('.wb-body');
  if (body) body.dataset.copilot = open ? 'open' : 'closed';
  const toggle = $<HTMLButtonElement>('[data-copilot-toggle]');
  if (toggle) {
    toggle.setAttribute('aria-pressed', open ? 'true' : 'false');
    toggle.classList.toggle('is-on', open);
  }
}

function initCopilotToggle(): void {
  const body = $('.wb-body');
  const toggle = $<HTMLButtonElement>('[data-copilot-toggle]');
  if (!body || !toggle) return;

  toggle.addEventListener('click', () => setCopilotOpen(!state.copilotOpen));
  $('[data-copilot-close]')?.addEventListener('click', () => setCopilotOpen(false));
}

function initCopilotScope(): void {
  const toggle = $<HTMLButtonElement>('[data-sources-toggle]');
  const pop = $<HTMLElement>('[data-sources-pop]');
  if (!toggle || !pop) return;

  const rows = $$<HTMLButtonElement>('[data-source-row]', pop);
  const nameEl = $('[data-sources-name]');
  const moreEl = $('[data-sources-more]');
  const iconEl = $<HTMLImageElement>('[data-sources-icon]');
  const activeName = 'shop-prod';

  const refresh = (): void => {
    const selected = rows.filter((row) => row.classList.contains('is-checked'));
    rows.forEach((row) => {
      const check = $('.wb-source-check', row);
      if (check) check.textContent = row.classList.contains('is-checked') ? '✓' : '';
    });
    const first = selected[0];
    if (nameEl) nameEl.textContent = first?.dataset.sourceName ?? '0 sources';
    if (iconEl) iconEl.src = first?.dataset.sourceIcon ?? '/icons/services/postgres.svg';
    if (moreEl) {
      moreEl.hidden = selected.length <= 1;
      moreEl.textContent = selected.length > 1 ? `+${selected.length - 1}` : '';
    }
  };

  toggle.addEventListener('click', () => {
    const open = pop.hidden;
    pop.hidden = !open;
    toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
  });

  rows.forEach((row) => {
    row.addEventListener('click', () => {
      row.classList.toggle('is-checked');
      refresh();
    });
  });

  $<HTMLButtonElement>('[data-sources-all]', pop)?.addEventListener('click', () => {
    rows.forEach((row) => row.classList.add('is-checked'));
    refresh();
  });

  $<HTMLButtonElement>('[data-sources-active]', pop)?.addEventListener('click', () => {
    rows.forEach((row) => row.classList.toggle('is-checked', row.dataset.sourceName === activeName));
    refresh();
  });

  pop.addEventListener('keydown', (event) => {
    if (event.key === 'Escape') {
      pop.hidden = true;
      toggle.setAttribute('aria-expanded', 'false');
      toggle.focus();
    }
  });

  refresh();
}

function initCopilotComposer(): void {
  const input = $<HTMLInputElement>('[data-copilot-input]');
  const send = $<HTMLButtonElement>('[data-copilot-send]');
  const scroll = $<HTMLElement>('[data-copilot-scroll]');
  const newChat = $<HTMLButtonElement>('[data-copilot-new-chat]');
  if (!input || !send || !scroll) return;

  const sendPrompt = (): void => {
    const text = input.value.trim();
    if (!text) return;
    input.value = '';

    const user = document.createElement('div');
    user.className = 'wb-chat-user wb-chat-dynamic';
    const bubble = document.createElement('p');
    bubble.textContent = text;
    user.appendChild(bubble);
    scroll.appendChild(user);

    const reply = document.createElement('div');
    reply.className = 'wb-chat-assistant wb-chat-dynamic';
    const note = document.createElement('p');
    note.textContent =
      'This browser demo is read-only. Connect an OpenAI-compatible endpoint in the desktop app to run live Copilot tools.';
    reply.appendChild(note);
    scroll.appendChild(reply);
    scroll.scrollTop = scroll.scrollHeight;
  };

  send.addEventListener('click', sendPrompt);
  input.addEventListener('keydown', (event) => {
    if (event.key === 'Enter') {
      event.preventDefault();
      sendPrompt();
    }
  });
  newChat?.addEventListener('click', () => {
    scroll.querySelectorAll('.wb-chat-dynamic').forEach((node) => node.remove());
    scroll.scrollTo({ top: 0, behavior: 'smooth' });
    input.focus();
  });
}

/* -------------------------------------------------------------------------- */
/*  PostgreSQL console                                                       */
/* -------------------------------------------------------------------------- */

function initPostgres(): void {
  const resultIsland = $('[data-result-island]');
  const runBtn = $<HTMLButtonElement>('[data-run-query]');
  const runLabel = $('[data-run-label]');
  const resultStatus = $('[data-result-status]');
  const rowsPill = $('[data-result-rows-pill]');
  const whereInput = $<HTMLInputElement>('[data-where-input]');
  const whereClear = $<HTMLButtonElement>('[data-where-clear]');
  const whereApply = $<HTMLButtonElement>('[data-where-apply]');
  const ordersEmpty = $('[data-orders-empty]');
  const rows = $$<HTMLTableRowElement>('.wb-order-row');
  const resultTabs = $$<HTMLButtonElement>('[data-result-tab]');
  let flashTimer = 0;
  let runTimer = 0;
  let running = false;

  const updateResultStatus = (): void => {
    if (state.activeResultTab === 'orders') {
      const count = state.ordersVisible;
      const label = `${count} ${count === 1 ? 'row' : 'rows'}`;
      if (resultStatus) resultStatus.textContent = `${label} · 14 ms`;
      if (rowsPill) {
        rowsPill.hidden = false;
        rowsPill.textContent = label;
      }
    } else {
      if (resultStatus) resultStatus.textContent = 'Query OK · 14 ms';
      if (rowsPill) rowsPill.hidden = true;
    }
  };

  const matchRow = (row: HTMLTableRowElement, raw: string): boolean => {
    const conditions = Array.from(
      raw.matchAll(/([a-z_][a-z0-9_]*)\s*(=|!=|>=|<=|>|<)\s*'?([^'\s]+)'?/gi),
    );
    if (conditions.length === 0) {
      return (row.textContent ?? '').toLowerCase().includes(raw);
    }
    return conditions.every((match) => {
      const column = (match[1] ?? '').toLowerCase();
      const op = match[2] ?? '=';
      const wanted = (match[3] ?? '').toLowerCase();
      let actual = '';
      let actualNumber = Number.NaN;
      let wantedNumber = Number.NaN;
      switch (column) {
        case 'id':
          actual = (row.dataset.id ?? '').toLowerCase();
          break;
        case 'customer_id':
        case 'customer':
          actual = (row.dataset.customerId ?? '').toLowerCase();
          break;
        case 'status':
          actual = (row.dataset.status ?? '').toLowerCase();
          break;
        case 'total_cents':
          actual = row.dataset.totalCents ?? '';
          actualNumber = Number(actual);
          wantedNumber = Number(wanted.replace(/[^0-9.-]/g, ''));
          break;
        default:
          actual = (row.textContent ?? '').toLowerCase();
          break;
      }
      if (op === '>') return actualNumber > wantedNumber;
      if (op === '<') return actualNumber < wantedNumber;
      if (op === '>=') return actualNumber >= wantedNumber;
      if (op === '<=') return actualNumber <= wantedNumber;
      if (op === '!=') return !actual.includes(wanted);
      return actual.includes(wanted);
    });
  };

  const applyWhereFilter = (): void => {
    const raw = (whereInput?.value ?? '').trim().toLowerCase();
    let visible = 0;
    rows.forEach((row) => {
      const match = !raw || matchRow(row, raw);
      row.hidden = !match;
      if (match) visible += 1;
    });
    state.ordersVisible = raw ? visible : 100;
    if (ordersEmpty) ordersEmpty.hidden = visible !== 0;
    updateResultStatus();
  };

  whereInput?.addEventListener('input', applyWhereFilter);
  whereInput?.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && whereInput.value) {
      whereInput.value = '';
      applyWhereFilter();
    }
    if (event.key === 'Enter') {
      event.preventDefault();
      applyWhereFilter();
    }
  });
  whereClear?.addEventListener('click', () => {
    if (whereInput) whereInput.value = '';
    applyWhereFilter();
    whereInput?.focus();
  });
  whereApply?.addEventListener('click', () => {
    applyWhereFilter();
    whereInput?.focus();
  });

  const activateResultTab = (name: ResultTab): void => {
    state.activeResultTab = name;
    resultTabs.forEach((tab) => {
      const active = tab.dataset.resultTab === name;
      tab.classList.toggle('is-active', active);
      tab.setAttribute('aria-selected', active ? 'true' : 'false');
    });
    const scope = resultIsland ?? document;
    $$<HTMLElement>('[data-result-pane]', scope).forEach((pane) => {
      pane.hidden = pane.dataset.resultPane !== name;
    });
    updateResultStatus();
  };

  resultTabs.forEach((tab) => {
    tab.addEventListener('click', () => {
      const name = tab.dataset.resultTab as ResultTab | undefined;
      if (name) activateResultTab(name);
    });
  });

  const runQuery = (): void => {
    if (running) return;
    running = true;
    window.clearTimeout(runTimer);
    window.clearTimeout(flashTimer);

    runBtn?.classList.add('is-running');
    if (runLabel) runLabel.textContent = 'Running…';

    runTimer = window.setTimeout(() => {
      running = false;
      runBtn?.classList.remove('is-running');
      if (runLabel) runLabel.textContent = 'Run';

      if (state.activeResultTab !== 'orders') activateResultTab('orders');

      if (resultIsland) {
        resultIsland.classList.remove('is-flashing');
        void resultIsland.offsetWidth;
        resultIsland.classList.add('is-flashing');
        flashTimer = window.setTimeout(() => resultIsland.classList.remove('is-flashing'), 700);
      }

      updateResultStatus();
    }, 420);
  };

  runBtn?.addEventListener('click', runQuery);

  window.addEventListener('keydown', (event) => {
    if (state.view !== 'postgres') return;
    if ((event.metaKey || event.ctrlKey) && event.key === 'Enter') {
      event.preventDefault();
      runQuery();
    }
  });

  applyWhereFilter();
  updateResultStatus();
}

/* -------------------------------------------------------------------------- */
/*  MongoDB                                                                   */
/* -------------------------------------------------------------------------- */

function initMongo(): void {
  const modeButtons = $$<HTMLButtonElement>('[data-mongo-mode]');
  const displayButtons = $$<HTMLButtonElement>('[data-mongo-display]');
  const datasets = $$<HTMLElement>('[data-mongo-dataset]');
  const filterInput = $<HTMLInputElement>('[data-mongo-filter]');
  const summary = $('[data-mongo-summary]');
  const docEls = $$<HTMLElement>('[data-mongo-doc]');

  const ignoredTokens = new Set([
    'gt',
    'gte',
    'lt',
    'lte',
    'ne',
    'in',
    'nin',
    'regex',
    'options',
    'and',
    'or',
    'not',
    'exists',
    'size',
    'elemMatch',
  ]);

  const updateSummary = (): void => {
    if (!summary) return;
    if (state.mongoMode === 'find') {
      const active = Boolean((filterInput?.value ?? '').trim());
      summary.textContent = active
        ? `${state.mongoVisible} of 5 documents · 64K collection`
        : '5 documents · 64K collection';
    } else {
      summary.textContent = '2 groups · 64K collection';
    }
  };

  const updateVisibility = (): void => {
    datasets.forEach((dataset) => {
      dataset.hidden = !(
        dataset.dataset.mongoDataset === state.mongoMode &&
        dataset.dataset.mongoView === state.mongoDisplay
      );
    });

    modeButtons.forEach((button) => {
      const active = button.dataset.mongoMode === state.mongoMode;
      button.classList.toggle('is-active', active);
      button.setAttribute('aria-selected', active ? 'true' : 'false');
    });

    displayButtons.forEach((button) => {
      const active = button.dataset.mongoDisplay === state.mongoDisplay;
      button.classList.toggle('is-active', active);
      button.setAttribute('aria-selected', active ? 'true' : 'false');
    });

    updateSummary();
  };

  const applyFilter = (): void => {
    const raw = (filterInput?.value ?? '').trim().toLowerCase();
    const tokens = (raw.match(/[a-z0-9_@.$-]+/g) ?? []).filter(
      (token) => !token.startsWith('$') && !ignoredTokens.has(token),
    );
    const ids = new Set<string>();

    docEls.forEach((el) => {
      const search = (el.dataset.search ?? '').toLowerCase();
      const match = tokens.length === 0 || tokens.every((token) => search.includes(token));
      el.hidden = !match;
      if (match && el.dataset.docId) ids.add(el.dataset.docId);
    });

    state.mongoVisible = ids.size;
    updateSummary();
  };

  modeButtons.forEach((button) => {
    button.addEventListener('click', () => {
      const mode = button.dataset.mongoMode as MongoMode | undefined;
      if (!mode) return;
      state.mongoMode = mode;
      updateVisibility();
    });
  });

  displayButtons.forEach((button) => {
    button.addEventListener('click', () => {
      const display = button.dataset.mongoDisplay as MongoDisplay | undefined;
      if (!display) return;
      state.mongoDisplay = display;
      updateVisibility();
    });
  });

  filterInput?.addEventListener('input', applyFilter);
  filterInput?.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && filterInput.value) {
      filterInput.value = '';
      applyFilter();
    }
  });

  applyFilter();
  updateVisibility();
}

/* -------------------------------------------------------------------------- */
/*  Kubernetes terminal                                                       */
/* -------------------------------------------------------------------------- */

const PODS_TABLE = `<span class="t-muted">NAME                              READY   STATUS             RESTARTS   AGE</span>
payments-api-7f9c8d-x2k9          0/1     <span class="t-red">CrashLoopBackOff</span>   7          14m
payments-worker-6c9b7d-q4w1       1/1     <span class="t-green">Running</span>            0          3h12m
orders-retry-consumer-5d8f6b-m2n8 1/1     <span class="t-green">Running</span>            0          42m
postgres-0                        1/1     <span class="t-green">Running</span>            0          2d4h`;

const NS_TABLE = `<span class="t-muted">NAME              STATUS   AGE</span>
default           <span class="t-green">Active</span>   214d
kube-node-lease   <span class="t-green">Active</span>   214d
kube-public       <span class="t-green">Active</span>   214d
kube-system       <span class="t-green">Active</span>   214d
observability     <span class="t-green">Active</span>   19d
payments          <span class="t-green">Active</span>   42d
staging           <span class="t-green">Active</span>   8d`;

const SVC_TABLE = `<span class="t-muted">NAME              TYPE        CLUSTER-IP     EXTERNAL-IP   PORT(S)     AGE</span>
payments-api      ClusterIP   10.96.14.22    &lt;none&gt;        8080/TCP    42d
payments-worker   ClusterIP   None           &lt;none&gt;        9090/TCP    42d
postgres          ClusterIP   10.96.22.9     &lt;none&gt;        5432/TCP    42d
rabbitmq          ClusterIP   10.96.31.7     &lt;none&gt;        5672/TCP    28d
minio             ClusterIP   10.96.44.3     &lt;none&gt;        9000/TCP    28d`;

const NODES_TABLE = `<span class="t-muted">NAME        STATUS   ROLES           AGE   VERSION</span>
prod-eu-a   <span class="t-green">Ready</span>    control-plane   42d   v1.31.4
prod-eu-b   <span class="t-green">Ready</span>    worker          38d   v1.31.4
prod-eu-c   <span class="t-green">Ready</span>    worker          38d   v1.31.4`;

const HELP_TEXT = `<span class="t-cyan t-bold">Supported demo commands</span>
  <span class="t-amber">kubectl get pods</span>                  list pods in namespace payments
  <span class="t-amber">kubectl get pods -n &lt;namespace&gt;</span>  target another namespace
  <span class="t-amber">kubectl get ns</span>                    list namespaces
  <span class="t-amber">kubectl get svc</span>                   list services
  <span class="t-amber">kubectl get nodes</span>                 list cluster nodes
  <span class="t-amber">kubectl describe pod &lt;name&gt;</span>      show pod details and events
  <span class="t-amber">kubectl logs &lt;pod&gt;</span>               print recent container logs
  <span class="t-amber">clear</span>                             clear the terminal
  <span class="t-amber">help</span>                              show this help`;

const DESCRIBE_API = `<span class="t-cyan t-bold">Name:</span>             payments-api-7f9c8d-x2k9
<span class="t-cyan t-bold">Namespace:</span>        payments
<span class="t-cyan t-bold">Node:</span>             prod-eu-b/10.42.1.18
<span class="t-cyan t-bold">Status:</span>           Running
<span class="t-cyan t-bold">Containers:</span>
  api:
    Image:          ghcr.io/kestrel-demo/payments-api:2.4.1
    State:          <span class="t-amber">Waiting (CrashLoopBackOff)</span>
    Last State:     Terminated
      Reason:       <span class="t-red">OOMKilled</span>
      Exit Code:    <span class="t-red">137</span>
    Restarts:       7
    Limits:         memory: 256Mi
    Env:            DATABASE_URL: <span class="t-purple">[REDACTED]</span> (secretKeyRef)
<span class="t-cyan t-bold">Events:</span>
  Warning  BackOff  2m (x41 over 14m)  Back-off restarting failed container api
  Normal   Pulled   14m                Successfully pulled image payments-api:2.4.1`;

const LOGS_API = `<span class="t-muted">2026-12-23T09:44:51Z</span> <span class="t-cyan">INFO</span>  ack order.retry message_id=8f3a9c1d
<span class="t-muted">2026-12-23T09:44:52Z</span> <span class="t-red">ERROR</span> failed to acknowledge order.retry: connection reset
<span class="t-muted">2026-12-23T09:44:53Z</span> <span class="t-amber">WARN</span>  retry consumer stalled: 0 active consumers
<span class="t-muted">2026-12-23T09:44:54Z</span> <span class="t-muted">DEBUG</span> broker=amqp://[REDACTED]@rabbitmq:5672
fatal error: runtime: out of memory`;

const LOGS_WORKER = `<span class="t-muted">2026-12-23T09:45:01Z</span> <span class="t-cyan">INFO</span>  worker heartbeat ok
<span class="t-muted">2026-12-23T09:45:01Z</span> <span class="t-cyan">INFO</span>  processed 214 jobs in the last 60s
<span class="t-muted">2026-12-23T09:45:02Z</span> <span class="t-amber">WARN</span>  upstream rabbitmq queue depth rising`;

function initTerminal(): void {
  const body = $('[data-term-body]');
  const output = $('[data-term-output]');
  const input = $<HTMLInputElement>('[data-term-input]');
  const chips = $$<HTMLButtonElement>('[data-term-cmd]');
  if (!body || !output || !input) return;

  const escapeHtml = (value: string): string =>
    value.replace(/[&<>"']/g, (char) => {
      switch (char) {
        case '&':
          return '&amp;';
        case '<':
          return '&lt;';
        case '>':
          return '&gt;';
        case '"':
          return '&quot;';
        default:
          return '&#39;';
      }
    });

  const scrollToBottom = (): void => {
    body.scrollTop = body.scrollHeight;
  };

  const appendEcho = (command: string): void => {
    const line = document.createElement('div');
    line.className = 'wb-term-line';
    line.innerHTML =
      '<span class="t-cyan">ops@prod-cluster</span> <span class="t-blue">~</span> <span class="t-muted">$</span> ';
    line.appendChild(document.createTextNode(command));
    output.appendChild(line);
  };

  const appendPre = (html: string): void => {
    const pre = document.createElement('pre');
    pre.className = 'wb-term-pre';
    pre.innerHTML = html;
    output.appendChild(pre);
  };

  const appendLine = (html: string): void => {
    const line = document.createElement('div');
    line.className = 'wb-term-line';
    line.innerHTML = html;
    output.appendChild(line);
  };

  const runCommand = (rawCommand: string): void => {
    const raw = rawCommand.trim();
    if (!raw) return;

    if (raw.toLowerCase() === 'clear') {
      output.replaceChildren();
      input.focus();
      return;
    }

    appendEcho(raw);
    const lower = raw.toLowerCase().replace(/\s+/g, ' ');

    if (lower === 'help' || lower === '?') {
      appendPre(HELP_TEXT);
    } else if (/^kubectl get (pods|pod|po)( |$)/.test(lower)) {
      const namespaceMatch = lower.match(/(?:-n|--namespace)[=\s]+([a-z0-9-]+)/);
      if (namespaceMatch && namespaceMatch[1] !== 'payments') {
        appendLine(
          `<span class="t-amber">No resources found in ${escapeHtml(namespaceMatch[1])} namespace.</span>`,
        );
      } else {
        appendPre(PODS_TABLE);
      }
    } else if (/^kubectl get (ns|namespaces?|namespace)( |$)/.test(lower)) {
      appendPre(NS_TABLE);
    } else if (/^kubectl get (svc|service|services)( |$)/.test(lower)) {
      appendPre(SVC_TABLE);
    } else if (/^kubectl get (nodes?|no)( |$)/.test(lower)) {
      appendPre(NODES_TABLE);
    } else if (/^kubectl (describe|desc) (pod|po) /.test(lower)) {
      const podMatch = raw.match(/^kubectl\s+(?:describe|desc)\s+(?:pod|po)\s+([a-z0-9.-]+)/i);
      const pod = podMatch?.[1] ?? '';
      if (pod.startsWith('payments-api')) {
        appendPre(DESCRIBE_API);
      } else if (pod.startsWith('payments-worker')) {
        appendPre(`<span class="t-cyan t-bold">Name:</span>             ${escapeHtml(pod)}
<span class="t-cyan t-bold">Namespace:</span>        payments
<span class="t-cyan t-bold">Status:</span>           Running
<span class="t-cyan t-bold">Restarts:</span>         0
<span class="t-cyan t-bold">Image:</span>            ghcr.io/kestrel-demo/payments-worker:2.4.1`);
      } else {
        appendLine(
          `<span class="t-red">Error from server (NotFound): pods "${escapeHtml(pod)}" not found</span>`,
        );
      }
    } else if (/^kubectl logs /.test(lower)) {
      const podMatch = raw.match(/^kubectl\s+logs\s+([a-z0-9.-]+)/i);
      const pod = podMatch?.[1] ?? '';
      if (pod.startsWith('payments-api')) {
        appendPre(LOGS_API);
      } else if (pod.startsWith('payments-worker')) {
        appendPre(LOGS_WORKER);
      } else {
        appendLine(
          `<span class="t-red">Error from server (NotFound): pods "${escapeHtml(pod)}" not found</span>`,
        );
      }
    } else {
      appendLine(
        `<span class="t-red">bash: ${escapeHtml(raw)}: command not found</span> <span class="t-muted">(type</span> <span class="t-amber">help</span><span class="t-muted">)</span>`,
      );
    }

    scrollToBottom();
    input.focus();
  };

  input.addEventListener('keydown', (event) => {
    if (event.key !== 'Enter') return;
    event.preventDefault();
    const command = input.value;
    input.value = '';
    runCommand(command);
  });

  chips.forEach((chip) => {
    chip.addEventListener('click', () => {
      const command = chip.dataset.termCmd;
      if (command) runCommand(command);
    });
  });

  body.addEventListener('click', () => {
    const selection = window.getSelection();
    if (!selection || selection.isCollapsed) {
      input.focus({ preventScroll: true });
    }
  });

  scrollToBottom();
}

/* -------------------------------------------------------------------------- */
/*  ER diagram                                                                */
/* -------------------------------------------------------------------------- */

function applyErTransform(): void {
  const stage = $('[data-er-stage]');
  if (!stage) return;
  stage.style.setProperty('--er-fit', state.erFit.toFixed(3));
  stage.style.setProperty('--er-zoom', state.erZoom.toFixed(2));
  const label = $('[data-er-label]');
  if (label) label.textContent = `${Math.round(state.erZoom * 100)}%`;
}

function computeErFit(): void {
  const viewport = $('[data-er-viewport]');
  const stage = $('[data-er-stage]');
  if (!viewport || !stage) return;
  const rect = viewport.getBoundingClientRect();
  if (rect.width < 20 || rect.height < 20) return;
  const fit = Math.min((rect.width - 24) / 640, (rect.height - 24) / 400);
  state.erFit = Math.max(0.32, Math.min(1.15, fit));
  applyErTransform();
}

function initEr(): void {
  const viewport = $('[data-er-viewport]');
  if (!viewport) return;

  $$<HTMLButtonElement>('[data-er-zoom]').forEach((button) => {
    button.addEventListener('click', () => {
      const action = button.dataset.erZoom;
      if (action === 'in') {
        state.erZoom = Math.min(1.6, Math.round((state.erZoom + 0.1) * 10) / 10);
      } else if (action === 'out') {
        state.erZoom = Math.max(0.6, Math.round((state.erZoom - 0.1) * 10) / 10);
      } else {
        state.erZoom = 1;
      }
      applyErTransform();
    });
  });

  if (typeof ResizeObserver !== 'undefined') {
    const observer = new ResizeObserver(() => computeErFit());
    observer.observe(viewport);
  } else {
    window.addEventListener('resize', computeErFit);
  }

  applyErTransform();
  computeErFit();
  window.requestAnimationFrame(computeErFit);
}

/* -------------------------------------------------------------------------- */
/*  MinIO / S3                                                                */
/* -------------------------------------------------------------------------- */

function initS3(): void {
  const filterInput = $<HTMLInputElement>('[data-s3-filter]');
  const rows = $$<HTMLButtonElement>('[data-s3-row]');
  const empty = $('[data-s3-empty]');
  const countEl = $('[data-s3-count]');
  const previewIcon = $('[data-s3-preview-icon]');
  const previewName = $('[data-s3-preview-name]');
  const previewKey = $('[data-s3-preview-key]');
  const previewSize = $('[data-s3-preview-size]');
  const previewType = $('[data-s3-preview-type]');
  const previewEtag = $('[data-s3-preview-etag]');
  const previewModified = $('[data-s3-preview-modified]');
  if (rows.length === 0) return;

  state.s3Selected = rows.find((row) => row.classList.contains('is-selected')) ?? rows[0];

  const updatePreview = (row: HTMLButtonElement): void => {
    if (previewName) previewName.textContent = row.dataset.name ?? '';
    if (previewKey) previewKey.textContent = `prod-exports/${row.dataset.key ?? ''}`;
    if (previewSize) previewSize.textContent = row.dataset.size ?? '';
    if (previewType) previewType.textContent = row.dataset.type ?? '';
    if (previewEtag) previewEtag.textContent = row.dataset.etag ?? '';
    if (previewModified) previewModified.textContent = row.dataset.modified ?? '';
    if (previewIcon) {
      previewIcon.className = `wb-preview-icon wb-file-badge ${row.dataset.badge ?? 'txt'}`;
      previewIcon.textContent = row.dataset.badgeLabel ?? 'FILE';
    }
  };

  const selectRow = (row: HTMLButtonElement): void => {
    state.s3Selected = row;
    rows.forEach((other) => {
      const selected = other === row;
      other.classList.toggle('is-selected', selected);
      other.setAttribute('aria-selected', selected ? 'true' : 'false');
    });
    updatePreview(row);
  };

  rows.forEach((row) => {
    row.addEventListener('click', () => selectRow(row));
  });

  const applyFilter = (): void => {
    const query = (filterInput?.value ?? '').trim().toLowerCase();
    let visible = 0;

    rows.forEach((row) => {
      const haystack = `${row.dataset.search ?? ''} ${row.dataset.name ?? ''} ${row.dataset.key ?? ''}`.toLowerCase();
      const match = !query || haystack.includes(query);
      row.hidden = !match;
      if (match) visible += 1;
    });

    if (countEl) countEl.textContent = `${visible} of ${rows.length} shown`;
    if (empty) empty.hidden = visible !== 0;

    if (state.s3Selected?.hidden) {
      const firstVisible = rows.find((row) => !row.hidden);
      if (firstVisible) selectRow(firstVisible);
    }
  };

  filterInput?.addEventListener('input', applyFilter);
  filterInput?.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && filterInput.value) {
      filterInput.value = '';
      applyFilter();
    }
  });

  if (state.s3Selected) updatePreview(state.s3Selected);
  applyFilter();
}

/* -------------------------------------------------------------------------- */
/*  Boot                                                                      */
/* -------------------------------------------------------------------------- */

function initWorkbench(): void {
  if (!$('#wb-window')) return;
  initSidebarToggle();
  initTabs();
  initExplorer();
  initSplitToggle();
  initCopilotToggle();
  initCopilotScope();
  initCopilotComposer();
  initPostgres();
  initMongo();
  initTerminal();
  initEr();
  initS3();
  setActiveView('postgres');
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', initWorkbench, { once: true });
} else {
  initWorkbench();
}

export {};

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
type WorkbenchTheme =
  | 'kestrel-midnight'
  | 'kestrel-dark'
  | 'kestrel-light'
  | 'tokyo-night'
  | 'catppuccin-mocha';
type SiteTheme = 'dark' | 'light';

const WORKBENCH_THEME_LABELS: Record<WorkbenchTheme, string> = {
  'kestrel-midnight': 'Kestrel Midnight',
  'kestrel-dark': 'Kestrel Dark',
  'kestrel-light': 'Kestrel Light',
  'tokyo-night': 'Tokyo Night',
  'catppuccin-mocha': 'Catppuccin Mocha',
};

interface QueueSampleMessage {
  messageId: string;
  orderId: string;
  attempt: number;
  routingKey: string;
  headers: Record<string, string | number>;
}

interface WorkbenchState {
  view: ViewId;
  split: 'bottom' | 'right';
  wbTheme: WorkbenchTheme;
  wbThemeManual: boolean;
  copilotOpen: boolean;
  sidebarOpen: boolean;
  activeResultTab: ResultTab;
  ordersVisible: number;
  mongoMode: MongoMode;
  mongoDisplay: MongoDisplay;
  mongoVisible: number;
  erZoom: number;
  erFit: number;
  s3Prefix: string;
  s3Selected: string | null;
  s3PdfZoom: number;
  queueSelected: string;
  queueTab: 'queues' | 'exchanges';
  queueExchangeSelected: string;
  queuePeeked: QueueSampleMessage[];
  queuePeeking: boolean;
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
  jenkins: { label: 'deploy-pipeline', icon: '/icons/services/jenkins.svg', crumb: VIEW_CRUMBS.jenkins },
};

const SQL_VIEWS: ReadonlySet<ViewId> = new Set(['postgres', 'mssql']);

const state: WorkbenchState = {
  view: 'postgres',
  split: 'bottom',
  wbTheme: 'kestrel-midnight',
  wbThemeManual: false,
  copilotOpen: true,
  sidebarOpen: true,
  activeResultTab: 'orders',
  ordersVisible: 100,
  mongoMode: 'find',
  mongoDisplay: 'table',
  mongoVisible: 5,
  erZoom: 1,
  erFit: 0.74,
  s3Prefix: 'exports/2026/',
  s3Selected: 'exports/2026/invoice-8f3a-x2k9.pdf',
  s3PdfZoom: 1,
  queueSelected: 'orders.retry',
  queueTab: 'queues',
  queueExchangeSelected: 'orders.events',
  queuePeeked: [],
  queuePeeking: false,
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

function escapeHtml(value: string): string {
  return value.replace(/[&<>"']/g, (char) => {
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
}

function highlightJson(raw: string): string {
  const escaped = raw.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  return escaped.replace(
    /("(?:\\.|[^"\\])*")(\s*:)?|\b(true|false|null)\b|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)/g,
    (
      match: string,
      str: string | undefined,
      colon: string | undefined,
      keyword: string | undefined,
      num: string | undefined,
    ) => {
      if (str !== undefined) {
        if (colon) {
          return `<span class="tok-key">${str}</span><span class="tok-punc">${colon}</span>`;
        }
        return `<span class="tok-str">${str}</span>`;
      }
      if (keyword !== undefined) return `<span class="tok-kw">${keyword}</span>`;
      if (num !== undefined) return `<span class="tok-num">${num}</span>`;
      return match;
    },
  );
}

function copyPreviewText(button: HTMLButtonElement, text: string): void {
  const label = $('span', button);
  const original = label?.textContent ?? 'Copy';
  const finish = (ok: boolean): void => {
    if (!label) return;
    label.textContent = ok ? 'Copied' : 'Select text';
    window.setTimeout(() => {
      if (label) label.textContent = original;
    }, 1400);
  };
  if (navigator.clipboard && window.isSecureContext) {
    navigator.clipboard
      .writeText(text)
      .then(() => finish(true))
      .catch(() => finish(false));
  } else {
    finish(false);
  }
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

function isWorkbenchTheme(value: string | undefined): value is WorkbenchTheme {
  return value !== undefined && value in WORKBENCH_THEME_LABELS;
}

function readSiteTheme(): SiteTheme {
  return document.documentElement.dataset.siteTheme === 'light' ? 'light' : 'dark';
}

function initWorkbenchTheme(): void {
  const root = $<HTMLElement>('.workbench') ?? $('#wb-window');
  const toggle = $<HTMLButtonElement>('[data-wb-theme-toggle]', root ?? document);
  const menu = $<HTMLElement>('[data-wb-theme-menu]', root ?? document);
  if (!root || !toggle || !menu) return;

  const options = $$<HTMLButtonElement>('[data-wb-theme-option]', menu);
  const current = $<HTMLElement>('[data-wb-theme-current]', menu);

  const setOpen = (open: boolean): void => {
    menu.hidden = !open;
    toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
    if (open) {
      const active = options.find((option) => option.classList.contains('is-active')) ?? options[0];
      active?.focus({ preventScroll: true });
    }
  };

  const applyTheme = (theme: WorkbenchTheme, manual = false): void => {
    state.wbTheme = theme;
    if (manual) state.wbThemeManual = true;
    root.dataset.wbTheme = theme;
    options.forEach((option) => {
      const active = option.dataset.wbThemeOption === theme;
      option.classList.toggle('is-active', active);
      option.setAttribute('aria-checked', active ? 'true' : 'false');
    });
    const label = WORKBENCH_THEME_LABELS[theme];
    if (current) current.textContent = label;
    toggle.setAttribute('aria-label', `Workbench theme: ${label}`);
    toggle.title = `Workbench theme: ${label}`;
  };

  options.forEach((option) => {
    option.addEventListener('click', () => {
      const theme = option.dataset.wbThemeOption;
      if (!isWorkbenchTheme(theme)) return;
      applyTheme(theme, true);
      setOpen(false);
      toggle.focus({ preventScroll: true });
    });
  });

  toggle.addEventListener('click', (event) => {
    event.stopPropagation();
    setOpen(menu.hidden);
  });

  document.addEventListener('click', (event) => {
    if (menu.hidden) return;
    const target = event.target as Node | null;
    if (target && (menu.contains(target) || toggle.contains(target))) return;
    setOpen(false);
  });

  document.addEventListener('keydown', (event) => {
    if (menu.hidden) return;
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopPropagation();
      setOpen(false);
      toggle.focus({ preventScroll: true });
      return;
    }
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      const currentIndex = options.indexOf(document.activeElement as HTMLButtonElement);
      if (currentIndex < 0) return;
      event.preventDefault();
      const delta = event.key === 'ArrowDown' ? 1 : -1;
      const next = options[(currentIndex + delta + options.length) % options.length];
      next?.focus({ preventScroll: true });
    }
  });

  const syncWithSiteTheme = (siteTheme: SiteTheme): void => {
    if (state.wbThemeManual) return;
    applyTheme(siteTheme === 'light' ? 'kestrel-light' : 'kestrel-midnight');
  };

  window.addEventListener('kestrel:site-theme', (event) => {
    const detail = (event as CustomEvent<{ theme?: string }>).detail;
    const theme: SiteTheme =
      detail?.theme === 'light' || detail?.theme === 'dark' ? detail.theme : readSiteTheme();
    syncWithSiteTheme(theme);
  });

  applyTheme(readSiteTheme() === 'light' ? 'kestrel-light' : 'kestrel-midnight');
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

type S3Kind = 'pdf' | 'json' | 'csv' | 'text' | 'binary';

interface S3Invoice {
  number: string;
  issued: string;
  due: string;
  customer: string;
  address: string;
  items: Array<{ description: string; qty: string; amount: string }>;
  total: string;
}

interface S3Entry {
  key: string;
  folder?: boolean;
  size?: string;
  modified?: string;
  mime?: string;
  kind?: S3Kind;
  body?: string;
  invoice?: S3Invoice;
}

const S3_BUCKET = 'prod-exports';

const S3_ENTRIES: S3Entry[] = [
  { key: 'exports/', folder: true },
  { key: 'exports/2026/', folder: true },
  { key: 'exports/2026/invoices/', folder: true },
  { key: 'exports/2026/logs/', folder: true },
  { key: 'exports/2026/reports/', folder: true },
  {
    key: 'exports/2026/invoice-8f3a-x2k9.pdf',
    size: '482 KB',
    modified: '2026-12-23T09:44:12Z',
    mime: 'application/pdf',
    kind: 'pdf',
    invoice: {
      number: 'INV-20418',
      issued: '2026-12-23',
      due: '2027-01-06',
      customer: 'Northwind Logistics',
      address: '1420 Harbor Ave, Seattle, WA 98126',
      items: [
        { description: 'Managed PostgreSQL cluster', qty: '1', amount: '$89.00' },
        { description: 'Object storage egress', qty: '240 GB', amount: '$24.90' },
        { description: 'RabbitMQ retry queue tier', qty: '1', amount: '$18.00' },
        { description: 'Priority support', qty: '1', amount: '$18.00' },
      ],
      total: '$149.90',
    },
  },
  {
    key: 'exports/2026/manifest-2026-12-22.json',
    size: '6 KB',
    modified: '2026-12-23T04:10:08Z',
    mime: 'application/json',
    kind: 'json',
    body: `{
  "exportId": "exp_2026_12_22",
  "bucket": "prod-exports",
  "prefix": "exports/2026/",
  "objects": 142880,
  "generatedAt": "2026-12-23T04:10:08Z",
  "checksum": "sha256:9f2c1a7e4b6d8031"
}`,
  },
  {
    key: 'exports/2026/reconciliation-x2k9.csv',
    size: '64 KB',
    modified: '2026-12-23T03:58:41Z',
    mime: 'text/csv',
    kind: 'csv',
    body: `invoice_id,customer,amount_cents,currency,status,issued_at
INV-20418,Northwind Logistics,14990,USD,paid,2026-12-23
INV-20417,Acme Robotics,8250,USD,paid,2026-12-22
INV-20416,Lumen Health,24000,USD,pending,2026-12-22
INV-20415,Vertex Labs,6420,USD,paid,2026-12-22`,
  },
  {
    key: 'exports/2026/README.txt',
    size: '1.2 KB',
    modified: '2026-12-23T02:15:00Z',
    mime: 'text/plain',
    kind: 'text',
    body: `prod-exports / 2026
===================

Daily exports from the orders and billing pipelines land in this prefix.
Objects are encrypted with SSE-S3 and retained for 90 days.

Folders:
  invoices/   generated customer invoices (PDF)
  logs/       export worker logs (text)
  reports/    reconciliation summaries (JSON, CSV)`,
  },
  {
    key: 'exports/2026/orders-2026-12-22.parquet',
    size: '18.4 MB',
    modified: '2026-12-23T04:10:03Z',
    mime: 'application/vnd.apache.parquet',
    kind: 'binary',
  },
  {
    key: 'exports/2026/invoices/invoice-2b7c-x2k9.pdf',
    size: '511 KB',
    modified: '2026-12-23T09:42:18Z',
    mime: 'application/pdf',
    kind: 'pdf',
    invoice: {
      number: 'INV-20417',
      issued: '2026-12-22',
      due: '2027-01-05',
      customer: 'Acme Robotics',
      address: '88 Mission St, San Francisco, CA 94105',
      items: [
        { description: 'Managed PostgreSQL cluster', qty: '1', amount: '$52.00' },
        { description: 'Object storage egress', qty: '120 GB', amount: '$12.50' },
        { description: 'Priority support', qty: '1', amount: '$18.00' },
      ],
      total: '$82.50',
    },
  },
  {
    key: 'exports/2026/invoices/invoice-71ae-x2k9.pdf',
    size: '468 KB',
    modified: '2026-12-22T18:04:51Z',
    mime: 'application/pdf',
    kind: 'pdf',
    invoice: {
      number: 'INV-20416',
      issued: '2026-12-22',
      due: '2027-01-05',
      customer: 'Lumen Health',
      address: '400 Cedar Ave, Minneapolis, MN 55401',
      items: [
        { description: 'Dedicated Redis cluster', qty: '1', amount: '$120.00' },
        { description: 'Managed PostgreSQL cluster', qty: '1', amount: '$89.00' },
        { description: 'RabbitMQ retry queue tier', qty: '1', amount: '$13.00' },
        { description: 'Priority support', qty: '1', amount: '$18.00' },
      ],
      total: '$240.00',
    },
  },
  {
    key: 'exports/2026/logs/export-worker-2026-12-23.log',
    size: '284 KB',
    modified: '2026-12-23T09:45:02Z',
    mime: 'text/plain',
    kind: 'text',
    body: `2026-12-23T09:41:02Z INFO  export worker started (prefix=exports/2026/)
2026-12-23T09:42:18Z INFO  wrote invoices/invoice-2b7c-x2k9.pdf (511 KB)
2026-12-23T09:43:07Z INFO  wrote manifest-2026-12-22.json (6 KB)
2026-12-23T09:44:12Z INFO  wrote invoice-8f3a-x2k9.pdf (482 KB)
2026-12-23T09:45:02Z INFO  export batch complete: 142880 objects scanned`,
  },
  {
    key: 'exports/2026/reports/daily-summary.json',
    size: '4 KB',
    modified: '2026-12-23T05:00:00Z',
    mime: 'application/json',
    kind: 'json',
    body: `{
  "date": "2026-12-22",
  "ordersExported": 48213,
  "invoicesGenerated": 1240,
  "failedJobs": 0,
  "storageBytes": 184120934,
  "status": "ok"
}`,
  },
  {
    key: 'exports/2026/reports/reconciliation-q4.csv',
    size: '128 KB',
    modified: '2026-12-23T05:00:04Z',
    mime: 'text/csv',
    kind: 'csv',
    body: `period,invoices,matched,unmatched,total_usd
2026-10,3980,3972,8,412880.50
2026-11,4120,4118,2,438210.75
2026-12,4210,4207,3,449102.40`,
  },
];

function s3DisplayName(entry: S3Entry): string {
  const trimmed = entry.key.replace(/\/+$/, '');
  const name = trimmed.split('/').pop() ?? trimmed;
  return entry.folder ? `${name}/` : name;
}

function s3ParentPrefix(prefix: string): string {
  const parts = prefix.split('/').filter(Boolean);
  if (parts.length <= 1) return '';
  return `${parts.slice(0, -1).join('/')}/`;
}

function s3ChildEntries(prefix: string): S3Entry[] {
  return S3_ENTRIES.filter((entry) => {
    if (!entry.key.startsWith(prefix)) return false;
    const rest = entry.key.slice(prefix.length);
    if (!rest) return false;
    if (entry.folder) {
      if (!rest.endsWith('/')) return false;
      return !rest.slice(0, -1).includes('/');
    }
    return !rest.includes('/');
  }).sort((left, right) => {
    if (Boolean(left.folder) !== Boolean(right.folder)) return left.folder ? -1 : 1;
    return s3DisplayName(left).localeCompare(s3DisplayName(right));
  });
}

function renderS3InvoicePage(invoice: S3Invoice): string {
  const rows = invoice.items
    .map(
      (item) =>
        `<tr><td>${escapeHtml(item.description)}</td><td class="num">${escapeHtml(item.qty)}</td><td class="num">${escapeHtml(item.amount)}</td></tr>`,
    )
    .join('');
  return `<div class="wb-pdf-page">
    <div class="wb-pdf-head">
      <div class="wb-pdf-brand"><span class="wb-pdf-mark">K</span><span>Kestrel Cloud</span></div>
      <span class="wb-pdf-head-label">Invoice</span>
    </div>
    <div class="wb-pdf-meta">
      <div class="wb-pdf-bill-to">
        <span class="wb-pdf-kicker">Bill to</span>
        <span class="wb-pdf-customer">${escapeHtml(invoice.customer)}</span>
        <p class="wb-pdf-address">${escapeHtml(invoice.address)}</p>
      </div>
      <div class="wb-pdf-facts">
        <div class="wb-pdf-fact"><span>Invoice</span><strong>${escapeHtml(invoice.number)}</strong></div>
        <div class="wb-pdf-fact"><span>Issued</span><strong>${escapeHtml(invoice.issued)}</strong></div>
        <div class="wb-pdf-fact"><span>Due</span><strong>${escapeHtml(invoice.due)}</strong></div>
      </div>
    </div>
    <table class="wb-pdf-table">
      <thead><tr><th>Description</th><th class="num">Qty</th><th class="num">Amount</th></tr></thead>
      <tbody>${rows}</tbody>
    </table>
    <div class="wb-pdf-totals">
      <div class="wb-pdf-total-row"><span>Subtotal</span><strong>${escapeHtml(invoice.total)}</strong></div>
      <div class="wb-pdf-total-row"><span>Tax (0%)</span><strong>$0.00</strong></div>
      <div class="wb-pdf-total-row is-grand"><span>Total due</span><strong>${escapeHtml(invoice.total)}</strong></div>
    </div>
    <div class="wb-pdf-foot">
      <span>Payment due within 14 days. Thank you for building with Kestrel.</span>
      <span class="wb-pdf-paid">Paid</span>
    </div>
  </div>`;
}

function parseCsvRows(body: string): string[][] {
  return body
    .trim()
    .split(/\r?\n/)
    .filter((line) => line.length > 0)
    .map((line) => line.split(','));
}

function initS3(): void {
  const root = $<HTMLElement>('[data-s3-root]');
  if (!root) return;

  const upBtn = $<HTMLButtonElement>('[data-s3-up]', root);
  const crumbs = $<HTMLElement>('[data-s3-breadcrumbs]', root);
  const refreshBtn = $<HTMLButtonElement>('[data-s3-refresh]', root);
  const downloadBtn = $<HTMLButtonElement>('[data-s3-download]', root);
  const filterInput = $<HTMLInputElement>('[data-s3-filter]', root);
  const filterCount = $<HTMLElement>('[data-s3-filter-count]', root);
  const list = $<HTMLElement>('[data-s3-list]', root);
  const preview = $<HTMLElement>('[data-s3-preview]', root);
  const countEl = $<HTMLElement>('[data-s3-count]', root);
  const prefixEl = $<HTMLElement>('[data-s3-prefix]', root);
  if (!list || !preview) return;

  const findSelectedEntry = (): S3Entry | undefined =>
    state.s3Selected
      ? S3_ENTRIES.find((entry) => !entry.folder && entry.key === state.s3Selected)
      : undefined;

  const renderBreadcrumbs = (): void => {
    if (!crumbs) return;
    const parts = state.s3Prefix.split('/').filter(Boolean);
    let html = `<button type="button" class="wb-crumb${parts.length === 0 ? ' is-current' : ''}" data-s3-crumb="">${escapeHtml(S3_BUCKET)}</button>`;
    let cumulative = '';
    parts.forEach((part, index) => {
      cumulative += `${part}/`;
      html += '<span class="wb-crumb-sep" aria-hidden="true">/</span>';
      const isLast = index === parts.length - 1;
      html += isLast
        ? `<span class="wb-crumb is-current">${escapeHtml(part)}</span>`
        : `<button type="button" class="wb-crumb" data-s3-crumb="${escapeHtml(cumulative)}">${escapeHtml(part)}</button>`;
    });
    crumbs.innerHTML = html;
  };

  const renderList = (): void => {
    const all = s3ChildEntries(state.s3Prefix);
    const query = (filterInput?.value ?? '').trim().toLowerCase();
    const tokens = query ? query.split(/\s+/) : [];
    const visible = all.filter((entry) => {
      if (tokens.length === 0) return true;
      const haystack = `${s3DisplayName(entry)} ${entry.key} ${entry.mime ?? ''}`.toLowerCase();
      return tokens.every((token) => haystack.includes(token));
    });

    let html = '';
    if (state.s3Prefix) {
      html += `<button type="button" class="wb-bucket-row is-parent" data-s3-parent>
        <svg viewBox="0 0 12 12" aria-hidden="true"><use href="#i-arrow-up" /></svg>
        <span class="wb-bucket-name">..</span>
        <span class="wb-bucket-parent-label">Parent folder</span>
      </button>`;
    }
    visible.forEach((entry) => {
      if (entry.folder) {
        html += `<button type="button" class="wb-bucket-row is-folder" data-s3-folder="${escapeHtml(entry.key)}" role="option" aria-selected="false">
          <svg viewBox="0 0 12 12" aria-hidden="true"><use href="#i-folder" /></svg>
          <span class="wb-bucket-name">${escapeHtml(s3DisplayName(entry))}</span>
        </button>`;
      } else {
        const selected = entry.key === state.s3Selected;
        html += `<button type="button" class="wb-bucket-row is-file${selected ? ' is-selected' : ''}" data-s3-file="${escapeHtml(entry.key)}" role="option" aria-selected="${selected ? 'true' : 'false'}">
          <svg viewBox="0 0 12 12" aria-hidden="true"><use href="#i-file" /></svg>
          <span class="wb-bucket-name">${escapeHtml(s3DisplayName(entry))}</span>
          <span class="wb-bucket-size">${escapeHtml(entry.size ?? '')}</span>
          <span class="wb-bucket-time">${escapeHtml(entry.modified ?? '')}</span>
        </button>`;
      }
    });
    if (visible.length === 0) {
      const message = query
        ? `No folders or files match &quot;${escapeHtml(query)}&quot;`
        : 'This prefix is empty.';
      html += `<p class="wb-bucket-empty">${message}</p>`;
    }
    list.innerHTML = html;

    if (countEl) {
      countEl.textContent = `${visible.length} ${visible.length === 1 ? 'object' : 'objects'}`;
    }
    if (filterCount) {
      filterCount.hidden = tokens.length === 0;
      filterCount.textContent = `${visible.length} / ${all.length}`;
    }
    if (prefixEl) prefixEl.textContent = state.s3Prefix ? `/${state.s3Prefix}` : '/';
    if (upBtn) upBtn.disabled = state.s3Prefix === '';
    if (downloadBtn) downloadBtn.disabled = !findSelectedEntry();
  };

  const attachPreviewHandlers = (entry: S3Entry): void => {
    const copyBtn = $<HTMLButtonElement>('[data-s3-copy]', preview);
    if (copyBtn) {
      copyBtn.addEventListener('click', () => copyPreviewText(copyBtn, entry.body ?? ''));
    }
    $<HTMLButtonElement>('[data-s3-pdf-fit]', preview)?.addEventListener('click', () => {
      state.s3PdfZoom = 1;
      renderPreview();
    });
    $<HTMLButtonElement>('[data-s3-pdf-out]', preview)?.addEventListener('click', () => {
      state.s3PdfZoom = Math.max(0.7, Math.round((state.s3PdfZoom - 0.1) * 10) / 10);
      renderPreview();
    });
    $<HTMLButtonElement>('[data-s3-pdf-in]', preview)?.addEventListener('click', () => {
      state.s3PdfZoom = Math.min(1.5, Math.round((state.s3PdfZoom + 0.1) * 10) / 10);
      renderPreview();
    });
  };

  const renderPreview = (): void => {
    const entry = findSelectedEntry();
    if (!entry) {
      preview.innerHTML = '<div class="wb-preview-empty">Select an object to preview it</div>';
      return;
    }

    const mime = entry.mime ?? 'application/octet-stream';
    const mimeClass =
      entry.kind === 'pdf'
        ? 'pdf'
        : entry.kind === 'json'
          ? 'json'
          : entry.kind === 'csv'
            ? 'csv'
            : entry.kind === 'text'
              ? 'text'
              : '';
    const header = `<div class="wb-bucket-preview-head">
      <span class="wb-preview-filename" title="${escapeHtml(entry.key)}">${escapeHtml(s3DisplayName(entry))}</span>
      <span class="wb-mime-pill${mimeClass ? ` ${mimeClass}` : ''}">${escapeHtml(mime)}</span>
    </div>`;

    let body = '';
    if (entry.kind === 'pdf' && entry.invoice) {
      const zoomLabel =
        Math.abs(state.s3PdfZoom - 1) < 0.001 ? 'Fit' : `${Math.round(state.s3PdfZoom * 100)}%`;
      body = `<div class="wb-preview-pane wb-pdf">
        <div class="wb-pdf-bar">
          <div class="wb-pdf-pager">
            <button type="button" class="wb-pdf-btn" disabled aria-label="Previous page" title="Previous page">
              <svg viewBox="0 0 12 12" aria-hidden="true"><use href="#i-chevron-left" /></svg>
            </button>
            <span class="wb-pdf-page-label">Page 1 / 1</span>
            <button type="button" class="wb-pdf-btn" disabled aria-label="Next page" title="Next page">
              <svg viewBox="0 0 12 12" aria-hidden="true"><use href="#i-chevron-right" /></svg>
            </button>
          </div>
          <div class="wb-pdf-tools">
            <button type="button" class="wb-pdf-btn is-fit" data-s3-pdf-fit aria-label="Reset zoom to fit" title="Reset zoom to fit">${escapeHtml(zoomLabel)}</button>
            <button type="button" class="wb-pdf-btn" data-s3-pdf-out aria-label="Zoom out" title="Zoom out">-</button>
            <button type="button" class="wb-pdf-btn" data-s3-pdf-in aria-label="Zoom in" title="Zoom in">+</button>
          </div>
        </div>
        <div class="wb-pdf-canvas">${renderS3InvoicePage(entry.invoice)}</div>
      </div>`;
    } else if (entry.kind === 'json') {
      body = `<div class="wb-preview-pane">
        <div class="wb-code-preview-bar">
          <span class="wb-code-lang">JSON</span>
          <button type="button" class="wb-copy-mini" data-s3-copy aria-label="Copy preview" title="Copy preview">
            <svg viewBox="0 0 12 12" aria-hidden="true"><use href="#i-copy" /></svg>
            <span>Copy</span>
          </button>
        </div>
        <div class="wb-code-preview"><pre><code>${highlightJson(entry.body ?? '')}</code></pre></div>
      </div>`;
    } else if (entry.kind === 'csv') {
      const rows = parseCsvRows(entry.body ?? '');
      const headRow = rows[0] ?? [];
      const bodyRows = rows.slice(1);
      const headHtml = headRow.map((cell) => `<th>${escapeHtml(cell)}</th>`).join('');
      const bodyHtml = bodyRows
        .map((row) => `<tr>${row.map((cell) => `<td>${escapeHtml(cell)}</td>`).join('')}</tr>`)
        .join('');
      body = `<div class="wb-preview-pane">
        <div class="wb-code-preview-bar">
          <span class="wb-code-lang">CSV</span>
          <button type="button" class="wb-copy-mini" data-s3-copy aria-label="Copy preview" title="Copy preview">
            <svg viewBox="0 0 12 12" aria-hidden="true"><use href="#i-copy" /></svg>
            <span>Copy</span>
          </button>
        </div>
        <div class="wb-csv-wrap">
          <table class="wb-csv-table">
            <thead><tr>${headHtml}</tr></thead>
            <tbody>${bodyHtml}</tbody>
          </table>
        </div>
      </div>`;
    } else if (entry.kind === 'text') {
      body = `<div class="wb-preview-pane">
        <div class="wb-code-preview-bar">
          <span class="wb-code-lang">TEXT</span>
          <button type="button" class="wb-copy-mini" data-s3-copy aria-label="Copy preview" title="Copy preview">
            <svg viewBox="0 0 12 12" aria-hidden="true"><use href="#i-copy" /></svg>
            <span>Copy</span>
          </button>
        </div>
        <div class="wb-code-preview"><pre class="wb-text-preview">${escapeHtml(entry.body ?? '')}</pre></div>
      </div>`;
    } else {
      body = `<div class="wb-preview-pane">
        <div class="wb-preview-binary">
          <span class="wb-mime-pill">${escapeHtml(mime)}</span>
          <strong>${escapeHtml(s3DisplayName(entry))}</strong>
          <p>${escapeHtml(entry.size ?? '')} · Binary object</p>
          <p class="wb-preview-hint">Inline preview is available for PDF, JSON, CSV, and text objects.</p>
        </div>
      </div>`;
    }

    preview.innerHTML = header + body;
    if (entry.kind === 'pdf') {
      const page = $<HTMLElement>('.wb-pdf-page', preview);
      if (page) page.style.setProperty('--pdf-zoom', state.s3PdfZoom.toFixed(2));
    }
    attachPreviewHandlers(entry);
  };

  const renderAll = (): void => {
    renderBreadcrumbs();
    renderList();
    renderPreview();
  };

  const navigate = (prefix: string): void => {
    state.s3Prefix = prefix;
    state.s3Selected = null;
    state.s3PdfZoom = 1;
    if (filterInput) filterInput.value = '';
    renderAll();
  };

  const selectFile = (key: string): void => {
    if (state.s3Selected !== key) state.s3PdfZoom = 1;
    state.s3Selected = key;
    renderList();
    renderPreview();
  };

  upBtn?.addEventListener('click', () => navigate(s3ParentPrefix(state.s3Prefix)));

  crumbs?.addEventListener('click', (event) => {
    const target = event.target as HTMLElement;
    const button = target.closest<HTMLButtonElement>('[data-s3-crumb]');
    if (!button) return;
    navigate(button.dataset.s3Crumb ?? '');
  });

  list.addEventListener('click', (event) => {
    const target = event.target as HTMLElement;
    const parent = target.closest<HTMLButtonElement>('[data-s3-parent]');
    if (parent) {
      navigate(s3ParentPrefix(state.s3Prefix));
      return;
    }
    const folder = target.closest<HTMLButtonElement>('[data-s3-folder]');
    if (folder?.dataset.s3Folder) {
      navigate(folder.dataset.s3Folder);
      return;
    }
    const file = target.closest<HTMLButtonElement>('[data-s3-file]');
    if (file?.dataset.s3File) selectFile(file.dataset.s3File);
  });

  filterInput?.addEventListener('input', renderList);
  filterInput?.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && filterInput.value) {
      filterInput.value = '';
      renderList();
    }
  });

  refreshBtn?.addEventListener('click', () => {
    refreshBtn.classList.remove('is-spinning');
    void refreshBtn.offsetWidth;
    refreshBtn.classList.add('is-spinning');
    window.setTimeout(() => refreshBtn.classList.remove('is-spinning'), 600);
    renderAll();
  });

  if (state.s3Selected && !findSelectedEntry()) state.s3Selected = null;
  renderAll();
}

/* -------------------------------------------------------------------------- */
/*  RabbitMQ                                                                  */
/* -------------------------------------------------------------------------- */

interface QueueSample {
  name: string;
  state: string;
  ready: number;
  unacked: number;
  consumers: number;
  inRate: string;
  outRate: string;
}

interface ExchangeSample {
  name: string;
  type: string;
  durable: boolean;
  internal: boolean;
}

const QUEUES: QueueSample[] = [
  { name: 'orders.retry', state: 'running', ready: 48200, unacked: 0, consumers: 0, inRate: '0.0', outRate: '0.0' },
  { name: 'orders.created', state: 'running', ready: 128, unacked: 4, consumers: 2, inRate: '12.4', outRate: '12.1' },
  { name: 'payments.webhook', state: 'running', ready: 0, unacked: 0, consumers: 3, inRate: '8.2', outRate: '8.2' },
  { name: 'payments.webhook_error', state: 'running', ready: 37, unacked: 0, consumers: 0, inRate: '0.0', outRate: '0.0' },
  { name: 'notifications.email', state: 'running', ready: 412, unacked: 12, consumers: 4, inRate: '6.8', outRate: '6.4' },
  { name: 'inventory.sync', state: 'running', ready: 56, unacked: 2, consumers: 1, inRate: '1.4', outRate: '1.3' },
];

const EXCHANGES: ExchangeSample[] = [
  { name: 'orders.events', type: 'topic', durable: true, internal: false },
  { name: 'amq.topic', type: 'topic', durable: true, internal: false },
  { name: 'dlx.orders', type: 'direct', durable: true, internal: false },
  { name: 'amq.direct', type: 'direct', durable: true, internal: false },
  { name: 'amq.fanout', type: 'fanout', durable: true, internal: false },
];

const EXCHANGE_BINDINGS: Record<string, Array<{ queue: string; routingKey: string }>> = {
  'orders.events': [
    { queue: 'orders.created', routingKey: 'order.created' },
    { queue: 'orders.retry', routingKey: 'order.retry' },
    { queue: 'payments.webhook', routingKey: 'payment.*' },
  ],
  'amq.topic': [{ queue: 'notifications.email', routingKey: 'notify.email' }],
  'dlx.orders': [
    { queue: 'orders.retry', routingKey: 'order.retry' },
    { queue: 'payments.webhook_error', routingKey: 'payment.failed' },
  ],
  'amq.direct': [{ queue: 'inventory.sync', routingKey: 'inventory.sync' }],
  'amq.fanout': [{ queue: 'inventory.sync', routingKey: '*' }],
};

const QUEUE_MESSAGES: Record<string, QueueSampleMessage[]> = {
  'orders.retry': [
    {
      messageId: 'msg_8f3a9c1d',
      orderId: 'ord_48211',
      attempt: 4,
      routingKey: 'orders.retry',
      headers: {
        'x-retry-reason': 'payment_capture_timeout',
        'x-original-exchange': 'orders.events',
        'x-death-count': 3,
      },
    },
    {
      messageId: 'msg_2c7e4b90',
      orderId: 'ord_48209',
      attempt: 2,
      routingKey: 'orders.retry',
      headers: {
        'x-retry-reason': 'inventory_reservation_expired',
        'x-original-exchange': 'orders.events',
        'x-death-count': 1,
      },
    },
  ],
  'orders.created': [
    {
      messageId: 'msg_71ae0c42',
      orderId: 'ord_48214',
      attempt: 1,
      routingKey: 'orders.created',
      headers: { 'x-original-exchange': 'orders.events', 'x-death-count': 0 },
    },
  ],
  'payments.webhook': [
    {
      messageId: 'msg_5b2d9e10',
      orderId: 'ord_48213',
      attempt: 1,
      routingKey: 'payments.webhook',
      headers: { 'x-original-exchange': 'orders.events', 'x-event-type': 'payment.captured' },
    },
  ],
  'payments.webhook_error': [
    {
      messageId: 'msg_93c1a7f4',
      orderId: 'ord_48208',
      attempt: 3,
      routingKey: 'payments.webhook_error',
      headers: { 'x-retry-reason': 'card_declined', 'x-death-count': 2 },
    },
  ],
  'notifications.email': [
    {
      messageId: 'msg_418d2b6c',
      orderId: 'ord_48212',
      attempt: 1,
      routingKey: 'notifications.email',
      headers: { 'x-template': 'order_receipt' },
    },
  ],
  'inventory.sync': [
    {
      messageId: 'msg_6a9f3c21',
      orderId: 'ord_48210',
      attempt: 2,
      routingKey: 'inventory.sync',
      headers: { 'x-warehouse': 'eu-west-1', 'x-death-count': 1 },
    },
  ],
};

function initQueue(): void {
  const root = $<HTMLElement>('[data-queue-root]');
  if (!root) return;

  const queueRows = $<HTMLElement>('[data-queue-rows]', root);
  const exchangeRows = $<HTMLElement>('[data-exchange-rows]', root);
  const details = $<HTMLElement>('[data-queue-details]', root);
  const statusEl = $<HTMLElement>('[data-queue-status]', root);
  const vhostFoot = $<HTMLElement>('[data-queue-vhost-foot]', root);
  const vhostSelect = $<HTMLSelectElement>('[data-queue-vhost]', root);
  const refreshBtn = $<HTMLButtonElement>('[data-queue-refresh]', root);
  const tabButtons = $$<HTMLButtonElement>('[data-queue-tab]', root);
  const tableWraps = $$<HTMLElement>('[data-queue-table]', root);
  if (!queueRows || !exchangeRows || !details) return;

  state.queuePeeked = (QUEUE_MESSAGES[state.queueSelected] ?? []).slice();

  const selectedQueue = (): QueueSample =>
    QUEUES.find((queue) => queue.name === state.queueSelected) ?? QUEUES[0]!;

  const renderQueueRows = (): void => {
    queueRows.innerHTML = QUEUES.map((queue) => {
      const selected = queue.name === state.queueSelected;
      return `<button type="button" class="wb-rmq-row${selected ? ' is-selected' : ''}" data-queue-row="${escapeHtml(queue.name)}" role="option" aria-selected="${selected ? 'true' : 'false'}">
        <span class="wb-rmq-name-cell"><span class="wb-rmq-queue-dot"></span><span class="wb-rmq-name">${escapeHtml(queue.name)}</span></span>
        <span class="wb-rmq-cell">${escapeHtml(queue.state)}</span>
        <span class="wb-rmq-cell wb-rmq-num">${queue.ready}</span>
        <span class="wb-rmq-cell wb-rmq-num">${queue.unacked}</span>
        <span class="wb-rmq-cell wb-rmq-num">${queue.consumers}</span>
        <span class="wb-rmq-cell wb-rmq-num">${escapeHtml(queue.inRate)}</span>
        <span class="wb-rmq-cell wb-rmq-num">${escapeHtml(queue.outRate)}</span>
      </button>`;
    }).join('');
  };

  const renderExchangeRows = (): void => {
    exchangeRows.innerHTML = EXCHANGES.map((exchange) => {
      const selected = exchange.name === state.queueExchangeSelected;
      return `<button type="button" class="wb-rmq-row wb-rmq-row-exchange${selected ? ' is-selected' : ''}" data-exchange-row="${escapeHtml(exchange.name)}" role="option" aria-selected="${selected ? 'true' : 'false'}">
        <span class="wb-rmq-name-cell"><span class="wb-rmq-name">${escapeHtml(exchange.name)}</span></span>
        <span class="wb-rmq-cell">${escapeHtml(exchange.type)}</span>
        <span class="wb-rmq-cell wb-rmq-num">${exchange.durable ? 'yes' : 'no'}</span>
        <span class="wb-rmq-cell wb-rmq-num">${exchange.internal ? 'yes' : 'no'}</span>
      </button>`;
    }).join('');
  };

  const renderMessageJson = (message: QueueSampleMessage): string =>
    highlightJson(
      JSON.stringify(
        {
          messageId: message.messageId,
          orderId: message.orderId,
          attempt: message.attempt,
          routingKey: message.routingKey,
          headers: message.headers,
        },
        null,
        2,
      ),
    );

  const renderQueueDetails = (): void => {
    const queue = selectedQueue();
    const isPeeking = state.queuePeeking;
    const peeked = state.queuePeeked;
    const peekedHtml =
      peeked.length > 0
        ? `<div class="wb-rmq-peeked-label">${peeked.length} peeked message(s)</div>${peeked
            .map(
              (message) => `<article class="wb-rmq-message">
                <div class="wb-rmq-message-head">
                  <span class="wb-rmq-message-queue">${escapeHtml(queue.name)}</span>
                  <span class="wb-rmq-redelivered">redelivered</span>
                </div>
                <pre class="wb-rmq-message-code"><code>${renderMessageJson(message)}</code></pre>
              </article>`,
            )
            .join('')}`
        : '<p class="wb-rmq-peeked-empty">No messages peeked yet. Click Peek Messages to inspect the head of the queue.</p>';

    details.innerHTML = `<div class="wb-rmq-details-scroll">
      <div class="wb-rmq-details-head">
        <div class="wb-rmq-details-title-row">
          <h3 class="wb-rmq-title">${escapeHtml(queue.name)}</h3>
          <button type="button" class="wb-rmq-investigate" data-investigate-queue aria-label="Investigate Queue" title="Ask Copilot to investigate this queue">
            <svg viewBox="0 0 14 14" aria-hidden="true"><use href="#i-copilot" /></svg>
            <span>Investigate Queue</span>
          </button>
        </div>
        <p class="wb-rmq-summary"><span class="wb-rmq-summary-state">${escapeHtml(queue.state)}</span>  ${queue.ready} ready  ${queue.unacked} unacked  ${queue.consumers} consumers</p>
      </div>
      <div class="wb-rmq-peek-row">
        <button type="button" class="wb-rmq-peek-btn${isPeeking ? ' is-busy' : ''}" data-peek-messages${isPeeking ? ' disabled' : ''}>
          <svg viewBox="0 0 14 14" aria-hidden="true"><use href="#i-eye" /></svg>
          <span>${isPeeking ? 'Peeking…' : 'Peek Messages'}</span>
        </button>
      </div>
      <div class="wb-rmq-note">
        <svg viewBox="0 0 14 14" aria-hidden="true"><use href="#i-alert" /></svg>
        <p>Peeking reads messages and requeues them without acknowledging.</p>
      </div>
      <div class="wb-rmq-peeked">${peekedHtml}</div>
    </div>`;
  };

  const renderExchangeDetails = (): void => {
    const exchange =
      EXCHANGES.find((item) => item.name === state.queueExchangeSelected) ?? EXCHANGES[0]!;
    const bindings = EXCHANGE_BINDINGS[exchange.name] ?? [];
    const bindingsHtml =
      bindings.length > 0
        ? `<div class="wb-rmq-bindings">
            <span class="wb-rmq-bindings-title">Bindings</span>
            ${bindings
              .map(
                (binding) => `<div class="wb-rmq-binding">
                  <span class="wb-rmq-binding-queue">${escapeHtml(binding.queue)}</span>
                  <span class="wb-rmq-binding-key">${escapeHtml(binding.routingKey)}</span>
                </div>`,
              )
              .join('')}
          </div>`
        : '';
    details.innerHTML = `<div class="wb-rmq-details-scroll">
      <div class="wb-rmq-details-head">
        <div class="wb-rmq-details-title-row">
          <h3 class="wb-rmq-title">${escapeHtml(exchange.name)}</h3>
          <span class="wb-rmq-type-pill">${escapeHtml(exchange.type)}</span>
        </div>
        <p class="wb-rmq-summary">${exchange.durable ? 'durable' : 'transient'}  vhost /</p>
      </div>
      <div class="wb-rmq-note">
        <svg viewBox="0 0 14 14" aria-hidden="true"><use href="#i-layers" /></svg>
        <p>Routes messages to bound queues using the ${escapeHtml(exchange.type)} exchange type.</p>
      </div>
      ${bindingsHtml}
    </div>`;
  };

  const renderDetails = (): void => {
    if (state.queueTab === 'exchanges') renderExchangeDetails();
    else renderQueueDetails();
  };

  const updateStatus = (): void => {
    if (statusEl) {
      if (state.queueTab === 'exchanges') {
        statusEl.textContent = `${EXCHANGES.length} exchanges`;
      } else {
        const queue = selectedQueue();
        if (state.queuePeeking) {
          statusEl.textContent = `Peeking messages from ${queue.name}…`;
        } else if (state.queuePeeked.length > 0) {
          statusEl.textContent = `Peeked ${state.queuePeeked.length} message(s) from ${queue.name}`;
        } else {
          statusEl.textContent = 'Ready';
        }
      }
    }
    if (vhostFoot && vhostSelect) vhostFoot.textContent = `vhost ${vhostSelect.value}`;
  };

  const openInvestigation = (): void => {
    setCopilotOpen(true);
    const copilot = $<HTMLElement>('[data-copilot-panel]');
    const scroll = $<HTMLElement>('[data-copilot-scroll]');
    if (scroll) scroll.scrollTo({ top: 0, behavior: 'smooth' });
    if (copilot) {
      copilot.classList.remove('is-investigating');
      void copilot.offsetWidth;
      copilot.classList.add('is-investigating');
      window.setTimeout(() => copilot.classList.remove('is-investigating'), 1300);
    }
  };

  const peekMessages = (): void => {
    if (state.queuePeeking) return;
    const queueName = state.queueSelected;
    state.queuePeeking = true;
    renderDetails();
    updateStatus();
    window.setTimeout(() => {
      state.queuePeeking = false;
      if (state.queueSelected === queueName) {
        state.queuePeeked = (QUEUE_MESSAGES[queueName] ?? []).slice();
      }
      renderDetails();
      updateStatus();
    }, 320);
  };

  const selectQueue = (name: string): void => {
    if (name === state.queueSelected) return;
    state.queueSelected = name;
    state.queuePeeked = [];
    state.queuePeeking = false;
    renderQueueRows();
    renderDetails();
    updateStatus();
  };

  const selectExchange = (name: string): void => {
    state.queueExchangeSelected = name;
    renderExchangeRows();
    if (state.queueTab === 'exchanges') renderDetails();
  };

  const setQueueTab = (tab: 'queues' | 'exchanges'): void => {
    state.queueTab = tab;
    tabButtons.forEach((button) => {
      const active = button.dataset.queueTab === tab;
      button.classList.toggle('is-active', active);
      button.setAttribute('aria-selected', active ? 'true' : 'false');
    });
    tableWraps.forEach((wrap) => {
      wrap.hidden = wrap.dataset.queueTable !== tab;
    });
    renderDetails();
    updateStatus();
  };

  queueRows.addEventListener('click', (event) => {
    const target = event.target as HTMLElement;
    const row = target.closest<HTMLButtonElement>('[data-queue-row]');
    if (row?.dataset.queueRow) selectQueue(row.dataset.queueRow);
  });

  exchangeRows.addEventListener('click', (event) => {
    const target = event.target as HTMLElement;
    const row = target.closest<HTMLButtonElement>('[data-exchange-row]');
    if (row?.dataset.exchangeRow) selectExchange(row.dataset.exchangeRow);
  });

  details.addEventListener('click', (event) => {
    const target = event.target as HTMLElement;
    if (target.closest('[data-investigate-queue]')) {
      openInvestigation();
      return;
    }
    if (target.closest('[data-peek-messages]')) peekMessages();
  });

  tabButtons.forEach((button) => {
    button.addEventListener('click', () => {
      const tab = button.dataset.queueTab;
      if (tab === 'queues' || tab === 'exchanges') setQueueTab(tab);
    });
  });

  vhostSelect?.addEventListener('change', updateStatus);

  refreshBtn?.addEventListener('click', () => {
    refreshBtn.classList.remove('is-spinning');
    void refreshBtn.offsetWidth;
    refreshBtn.classList.add('is-spinning');
    window.setTimeout(() => refreshBtn.classList.remove('is-spinning'), 600);
    renderQueueRows();
    renderExchangeRows();
    renderDetails();
    updateStatus();
  });

  renderQueueRows();
  renderExchangeRows();
  renderDetails();
  updateStatus();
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
  initWorkbenchTheme();
  initCopilotToggle();
  initCopilotScope();
  initCopilotComposer();
  initPostgres();
  initMongo();
  initTerminal();
  initEr();
  initS3();
  initQueue();
  setActiveView('postgres');
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', initWorkbench, { once: true });
} else {
  initWorkbench();
}

export {};

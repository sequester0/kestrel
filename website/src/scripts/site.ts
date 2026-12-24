import { startFlock } from './flock';

type SiteTheme = 'dark' | 'light';
const SITE_THEME_KEY = 'kestrel-site-theme';

function readSiteTheme(): SiteTheme {
  try {
    return localStorage.getItem(SITE_THEME_KEY) === 'light' ? 'light' : 'dark';
  } catch {
    return 'dark';
  }
}

function applySiteTheme(theme: SiteTheme, persist: boolean): void {
  document.documentElement.dataset.siteTheme = theme;

  const meta = document.querySelector<HTMLMetaElement>('meta[name="theme-color"]');
  if (meta) meta.content = theme === 'light' ? '#FAFAFA' : '#0A0A0A';

  const label = theme === 'light' ? 'Switch to dark theme' : 'Switch to light theme';
  document.querySelectorAll<HTMLButtonElement>('[data-site-theme-toggle]').forEach((button) => {
    button.setAttribute('aria-label', label);
    button.title = label;
  });

  if (persist) {
    try {
      localStorage.setItem(SITE_THEME_KEY, theme);
    } catch {
      /* storage unavailable: keep the session toggle */
    }
  }

  window.dispatchEvent(new CustomEvent('kestrel:site-theme', { detail: { theme } }));
}

function initSiteTheme(): void {
  let theme = readSiteTheme();
  applySiteTheme(theme, false);

  document.querySelectorAll<HTMLButtonElement>('[data-site-theme-toggle]').forEach((button) => {
    button.addEventListener('click', () => {
      theme = theme === 'dark' ? 'light' : 'dark';
      applySiteTheme(theme, true);
    });
  });
}

function initMobileMenu(): void {
  const toggle = document.querySelector<HTMLButtonElement>('[data-menu-toggle]');
  const menu = document.querySelector<HTMLElement>('[data-mobile-menu]');
  if (!toggle || !menu) return;

  const setOpen = (open: boolean): void => {
    toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
    menu.hidden = !open;
    toggle.classList.toggle('is-open', open);
  };

  toggle.addEventListener('click', () => {
    setOpen(menu.hidden);
  });

  menu.querySelectorAll('a').forEach((link) => {
    link.addEventListener('click', () => setOpen(false));
  });

  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && !menu.hidden) {
      setOpen(false);
      toggle.focus();
    }
  });

  window.addEventListener('resize', () => {
    if (window.innerWidth >= 1024) setOpen(false);
  });
}

async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard && window.isSecureContext) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    /* fall through to legacy path */
  }

  try {
    const area = document.createElement('textarea');
    area.value = text;
    area.setAttribute('readonly', '');
    area.style.position = 'fixed';
    area.style.opacity = '0';
    document.body.appendChild(area);
    area.select();
    const legacyDocument = document as unknown as { execCommand?: (commandId: string) => boolean };
    const copied = legacyDocument.execCommand?.('copy') ?? false;
    document.body.removeChild(area);
    return copied;
  } catch {
    return false;
  }
}

function initCopyButtons(): void {
  document.querySelectorAll<HTMLButtonElement>('[data-copy-command]').forEach((button) => {
    const text = button.dataset.copyText ?? '';
    const label = button.querySelector<HTMLElement>('[data-copy-label]');
    const idleLabel = label?.textContent ?? 'Copy';
    const idleIcon = button.querySelector<HTMLElement>('[data-copy-idle]');
    const doneIcon = button.querySelector<HTMLElement>('[data-copy-done]');
    const targetSelector = button.dataset.copyTarget;
    const target = targetSelector ? document.querySelector<HTMLElement>(targetSelector) : null;
    let timer: number | undefined;

    button.addEventListener('click', async () => {
      const ok = await copyText(text);
      if (!ok) {
        if (target) {
          try {
            const range = document.createRange();
            range.selectNodeContents(target);
            const selection = window.getSelection();
            selection?.removeAllRanges();
            selection?.addRange(range);
          } catch {
            /* selection is best-effort */
          }
        }
        if (label) label.textContent = 'Press Ctrl+C';
        window.clearTimeout(timer);
        timer = window.setTimeout(() => {
          if (label) label.textContent = idleLabel;
        }, 2600);
        return;
      }
      if (label) label.textContent = 'Copied';
      button.classList.add('is-copied');
      button.dataset.copied = 'true';
      if (idleIcon) idleIcon.classList.add('hidden');
      if (doneIcon) doneIcon.classList.remove('hidden');
      window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        if (label) label.textContent = idleLabel;
        button.classList.remove('is-copied');
        delete button.dataset.copied;
        if (idleIcon) idleIcon.classList.remove('hidden');
        if (doneIcon) doneIcon.classList.add('hidden');
      }, 1700);
    });
  });
}

function initFooterYear(): void {
  const year = String(new Date().getFullYear());
  document.querySelectorAll<HTMLElement>('[data-current-year]').forEach((el) => {
    el.textContent = year;
  });
}

function initNavbarScroll(): void {
  const nav = document.querySelector<HTMLElement>('[data-site-nav]');
  if (!nav) return;

  const threshold = 12;
  const sync = (): void => {
    nav.classList.toggle('is-scrolled', window.scrollY > threshold);
  };

  sync();
  window.addEventListener('scroll', sync, { passive: true });
}

// The hero flock reacts to the mouse, so it stays off on touch devices.
function initFlock(): void {
  const canvas = document.querySelector<HTMLCanvasElement>('[data-flock]');
  const wanted = window.matchMedia(
    '(hover: hover) and (pointer: fine) and (prefers-reduced-motion: no-preference)',
  ).matches;
  const section = document.querySelector<HTMLElement>('#workbench');
  const demoWindow = document.querySelector<HTMLElement>('#wb-window');
  if (canvas && section && demoWindow && wanted) startFlock(canvas, section, demoWindow);
}

type DownloadOs = 'windows' | 'macos' | 'linux';

function detectDownloadOs(): DownloadOs | null {
  const nav = navigator as Navigator & {
    userAgentData?: { platform?: string; mobile?: boolean };
  };
  const legacyPlatform = (navigator as unknown as { platform?: string }).platform;
  const ua = (nav.userAgent ?? '').toLowerCase();

  if (nav.userAgentData?.mobile || /android|iphone|ipad|ipod|mobile/.test(ua)) return null;

  const tokens = [nav.userAgentData?.platform, legacyPlatform, nav.userAgent]
    .filter((value): value is string => typeof value === 'string' && value.length > 0)
    .join(' ')
    .toLowerCase();

  if (/cros|chrome os/.test(tokens)) return null;
  if (/windows|win32|win64/.test(tokens)) return 'windows';
  if (/macos|macintosh|mac os|macintel/.test(tokens)) return 'macos';
  if (/linux/.test(tokens)) return 'linux';
  return null;
}

function initDownloadButtons(): void {
  const os = detectDownloadOs();
  if (!os) return;

  document.querySelectorAll<HTMLElement>('[data-os-download]').forEach((link) => {
    link.dataset.os = os;
  });
}

function initSite(): void {
  initSiteTheme();
  initNavbarScroll();
  initMobileMenu();
  initCopyButtons();
  initFooterYear();
  initDownloadButtons();
  initFlock();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', initSite, { once: true });
} else {
  initSite();
}

export {};
